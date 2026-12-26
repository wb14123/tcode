-- Test harness for tcode.lua. Run headless, e.g.:
--   nvim --headless -l runner.lua <tcode.lua path> [--tmp <dir>] [suite files...]
--
-- Loads the real tcode.lua with test accessors injected IN MEMORY (before the
-- final `return M`), then loads and runs every suite file passed as an arg.
-- The production file itself is never modified.
--
-- Suite files are plain Lua chunks that register tests via the globals
-- provided here: `test(name, fn)`, `check(cond, msg)`, `T` (module internals),
-- `ns`, and the helpers `new_buf`, `seed`, `lines_of`, `windowed_render`,
-- `clear_errors`, `recorded_errors`, `tmp_dir`.
-- `T.reset_model()` rebinds the model (and its per-model renderer state) for a
-- fresh test.
--
-- Exit code is 0 only when every assertion passes; the final line always has
-- the shape `TOTAL: <N> passed, <M> failed` so callers can parse it.

local module_path = arg[1]
assert(module_path, 'usage: nvim --headless -l runner.lua <tcode.lua path> [--tmp <dir>] [suite files...]')

-- ---------------------------------------------------------------- module load
local f = assert(io.open(module_path, 'r'), 'cannot open ' .. module_path)
local src = f:read('*all')
f:close()

assert(src:find('return M', 1, true), 'tcode.lua must end with `return M` for the test harness')

local accessors = [[
M.__test = {
  with_modifiable = with_modifiable,
  render_event = render_event,
  collapse_thinking = collapse_thinking,
  toggle_thinking = toggle_thinking,
  create_jsonl_reader = create_jsonl_reader,
  model = model,
  apply = apply,
  render = render,
  render_batch = render_batch,
  content_of = content_of,
  updated_content_text = updated_content_text,
  -- element_at_row returns the element only (single return) so suites that
  -- compare directly (`T.element_at_row(m, buf, row) == el`) keep working;
  -- the tuple (element, offset) is exposed as element_at_row_full.
  element_at_row = function(model, buf, row)
    return select(1, element_at_row(model, buf, row))
  end,
  element_at_row_full = element_at_row,
  -- Keymap handler bodies (what the `o` / `<C-k>` / `gb` / `gn` / `gl` keymaps
  -- invoke).
  keymap_o = keymap_o,
  keymap_ck = keymap_ck,
  keymap_gb = keymap_gb,
  keymap_gn = keymap_gn,
  keymap_gl = keymap_gl,
  -- Session name helper: the stored name read for the `gn` popup prefill.
  session_meta_name = session_meta_name,
  -- Token limit helper: the stored limit read for the `gl` popup prefill.
  session_token_limit = session_token_limit,
  -- Status line helper: composes the usage text with the token limit.
  usage_with_limit = usage_with_limit,
  -- Edit-window insert-mode handlers (the `/` and `<Tab>` keymaps).
  keymap_slash = keymap_slash,
  keymap_tab = keymap_tab,
  get_renderer_state = get_renderer_state,
  project_element = project_element,
  action_at = action_at,
  element_chrome_spans = element_chrome_spans,
  element_row_highlights = element_row_highlights,
  element_layout = element_layout,
  tail_lines = tail_lines,
  -- Edit-diff core (pure: args scanning, hunk rows, capped window, cache).
  scan_edit_args = scan_edit_args,
  edit_diff_usable = edit_diff_usable,
  hunk_rows = hunk_rows,
  diff_window = diff_window,
  edit_diff_for = edit_diff_for,
  row_element_at = row_element_at,
  element_row = element_row,
  set_element_row = set_element_row,
  close_open_elements = close_open_elements,
  toggle_thinking_element = toggle_thinking_element,
  shquote = shquote,
  reset_model = function()
    model = new_model()
    -- Belt and suspenders: a fresh model already gets a fresh weak-keyed
    -- renderer state with first_event = true; reset it explicitly anyway.
    get_renderer_state(model).first_event = true
    M.__test.model = model
    return model
  end,
}
return M
]]
src = src:gsub('return M%s*$', accessors, 1)
local chunk, load_err = load(src, module_path)
assert(chunk, 'failed to load ' .. module_path .. ': ' .. tostring(load_err))
local M = chunk()
local T = M.__test

-- ------------------------------------------------------------ error recording
-- The display code reports recoverable render/flush errors through
-- nvim_err_writeln. Patch it so suites can assert that nothing was reported.
-- The original is intentionally not restored: the runner process exits right
-- after the report, and recorded errors are echoed to stdout (see the footer)
-- so they stay visible in the test output.
local recorded_errors = {}
vim.api.nvim_err_writeln = function(msg)
  table.insert(recorded_errors, tostring(msg))
end

local function clear_errors()
  -- Clear in place: the patched nvim_err_writeln and the `recorded_errors`
  -- global both reference this same table; rebinding the local would orphan
  -- one of them and make later assertions read stale data.
  for k in pairs(recorded_errors) do
    recorded_errors[k] = nil
  end
end

-- --------------------------------------------------------------- test registry
-- All report output goes through emit(): in `nvim -l` mode, print() writes to
-- stderr, but callers (cargo test / scripts) parse the report from stdout, so
-- write it explicitly to io.stdout for a deterministic stream.
local function emit(line)
  io.stdout:write(line, '\n')
  io.stdout:flush()
end

local suites = {}
local current_suite = nil
local current_test = nil
local passed, failed = 0, 0

local function test(name, fn)
  assert(current_suite, 'test() called outside a suite')
  table.insert(current_suite.tests, { name = name, fn = fn })
end

local function check(cond, msg)
  local prefix = current_test and (current_test.suite .. '.') or ''
  if cond then
    passed = passed + 1
    emit('PASS: ' .. prefix .. msg)
  else
    failed = failed + 1
    emit('FAIL: ' .. prefix .. msg)
  end
end

-- ------------------------------------------------------------------- helpers
local ns = vim.api.nvim_create_namespace('tcode_lua_tests')

local function new_buf()
  -- Scratch buffer, content seeded modifiable then locked read-only (matches
  -- create_display_buffer's modifiable=false invariant).
  local b = vim.api.nvim_create_buf(false, true)
  vim.bo[b].modifiable = false
  return b
end

local function seed(b, content)
  vim.bo[b].modifiable = true
  vim.api.nvim_buf_set_lines(b, 0, -1, false, content)
  vim.bo[b].modifiable = false
end

local function lines_of(b)
  return vim.api.nvim_buf_get_lines(b, 0, -1, false)
end

-- Mirrors create_jsonl_reader's batch window: render_event only ever runs
-- inside a modifiable window in production, so direct calls wrap the same way.
local function windowed_render(b, event, bulk)
  T.with_modifiable(b, function()
    T.render_event(b, ns, event, nil, bulk)
  end)
end

-- ------------------------------------------------------------------- tmp dir
-- `--tmp <dir>`: provided by the Rust test (which owns cleanup). Otherwise a
-- unique dir under <repo>/target/test-tmp/lua-tests/ is created and removed
-- on exit (both success and failure paths).
local tmp_dir = nil
local own_tmp = false
local argv = {}
local i = 2
while i <= #arg do
  if arg[i] == '--tmp' then
    tmp_dir = arg[i + 1]
    i = i + 2
  else
    table.insert(argv, arg[i])
    i = i + 1
  end
end

if not tmp_dir then
  local repo = module_path:match('^(.*)/tcode/lua/tcode%.lua$') or vim.fn.getcwd()
  local root = repo .. '/target/test-tmp/lua-tests'
  vim.fn.mkdir(root, 'p')
  math.randomseed(os.time() + vim.fn.getpid())
  tmp_dir = root .. '/' .. string.format('%08x%08x', math.random(0, 0x7fffffff), math.random(0, 0x7fffffff))
  own_tmp = true
end
-- Create the tmp dir whether it was supplied via --tmp or auto-generated.
vim.fn.mkdir(tmp_dir, 'p')

-- ------------------------------------------------------------------- run all
local function main()
  assert(#argv > 0, 'no suite files given')
  emit('tcode.lua test runner: ' .. module_path .. ' (' .. #argv .. ' suites)')
  emit('tmp dir: ' .. tmp_dir)

  -- Globals used by suite chunks (plain dofile, no require paths).
  _G.test = test
  _G.check = check
  _G.T = T
  _G.M = M
  _G.ns = ns
  _G.new_buf = new_buf
  _G.seed = seed
  _G.lines_of = lines_of
  _G.windowed_render = windowed_render
  _G.clear_errors = clear_errors
  _G.recorded_errors = recorded_errors
  _G.tmp_dir = tmp_dir

  -- Load suites (registers tests), then run them.
  for _, file in ipairs(argv) do
    local suite = { name = file:match('([^/]+)%.lua$') or file, tests = {} }
    current_suite = suite
    local ok, err = pcall(dofile, file)
    current_suite = nil
    if not ok then
      failed = failed + 1
      emit('ERROR: cannot load suite ' .. file .. ': ' .. tostring(err))
    else
      table.insert(suites, suite)
    end
  end

  for _, suite in ipairs(suites) do
    for _, t in ipairs(suite.tests) do
      current_test = { suite = suite.name, name = t.name }
      local ok, err = pcall(t.fn)
      current_test = nil
      if not ok then
        failed = failed + 1
        emit('ERROR: ' .. suite.name .. '.' .. t.name .. ': ' .. tostring(err))
      end
    end
  end
end

local ok, err = pcall(main)
if own_tmp then
  vim.fn.delete(tmp_dir, 'rf')
end
if #recorded_errors > 0 then
  emit(string.format('recorded nvim_err_writeln errors (%d):', #recorded_errors))
  for _, msg in ipairs(recorded_errors) do
    emit('  ' .. msg)
  end
end
if not ok then
  emit('FATAL: ' .. tostring(err))
  emit(string.format('TOTAL: %d passed, %d failed', passed, failed))
  os.exit(1)
end
emit(string.format('TOTAL: %d passed, %d failed', passed, failed))
os.exit(failed > 0 and 1 or 0)
