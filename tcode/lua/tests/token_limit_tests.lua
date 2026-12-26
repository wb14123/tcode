-- Token usage limit tests: the `gl` input popup, the set-token-limit command it
-- builds, the stored-limit prefill helper, and the usage status helper. The CLI
-- shell-out is stubbed the same way as in session_name_tests.lua, so no server
-- runs here.

-- A fixture directory under the harness tmp dir (the runner removes it).
local function fixture_dir(tag)
  local dir = tmp_dir .. '/token-limit-' .. tag
  vim.fn.mkdir(dir, 'p')
  return dir
end

local function write_file(path, content)
  local file = assert(io.open(path, 'w'))
  file:write(content)
  file:close()
end

-- Stub vim.fn.system and the session info, run fn, then restore both before
-- any check runs. Returns the command strings fn caused.
local function with_stubbed_system(fn)
  local orig_system = vim.fn.system
  local orig_exe = M.exe_path
  local orig_session = M.session_id
  M.exe_path = '/fake/tcode'
  M.session_id = 'sess1'
  local calls = {}
  vim.fn.system = function(cmd)
    calls[#calls + 1] = cmd
    return ''
  end
  local ok, err = pcall(fn, calls)
  vim.fn.system = orig_system
  M.exe_path = orig_exe
  M.session_id = orig_session
  return calls, ok, err
end

-- Type into the popup of keymap_gl and accept it. Returns the shell-out calls.
local function submit(dir, text)
  local handle = nil
  local calls, ok, err = with_stubbed_system(function()
    handle = T.keymap_gl(dir, false)
    if not handle then return end
    if text then
      vim.api.nvim_buf_set_lines(handle.buf, 0, -1, false, { text })
    end
    handle.accept()
  end)
  if handle and vim.api.nvim_win_is_valid(handle.win) then handle.cancel() end
  return calls, ok, err
end

test('token limit: Enter submits a valid percentage as a set-token-limit command', function()
  local dir = fixture_dir('set')
  local calls, ok, err = submit(dir, ' 80 ')
  check(ok, 'accept runs without error: ' .. tostring(err))
  check(#calls == 1, 'one set-token-limit shell-out')
  local cmd = calls[1] or ''
  check(cmd:find("set-token-limit -- '80' 2>&1", 1, true) ~= nil,
    'the command carries -- and the trimmed, quoted value, got ' .. cmd)
  check(cmd:find("sess1", 1, true) ~= nil, 'the command carries the session id')
  check(cmd:find('--clear', 1, true) == nil, 'a set command never clears')
end)

test('token limit: the command quotes the executable, the session id, and the value', function()
  local dir = fixture_dir('quoting')
  local calls, ok, err = submit(dir, "8'0")
  check(ok, 'accept runs without error: ' .. tostring(err))
  check(#calls == 1, 'one set-token-limit shell-out')
  local cmd = calls[1] or ''
  check(cmd:find('set-token-limit -- \'8\'\\\'\'0\' 2>&1', 1, true) ~= nil,
    'the value is single-quoted with escaped quotes, got ' .. cmd)
  check(cmd:find("'/fake/tcode' --session='sess1' set-token-limit", 1, true) == 1,
    'the executable path and the session id are quoted, got ' .. cmd)
end)

test('token limit: an empty input clears the limit', function()
  local dir = fixture_dir('clear-empty')
  local calls, ok, err = submit(dir, nil)
  check(ok, 'accept runs without error: ' .. tostring(err))
  check(#calls == 1, 'one set-token-limit shell-out')
  local cmd = calls[1] or ''
  check(cmd:find('set-token-limit --clear 2>&1', 1, true) ~= nil,
    'an empty input clears, got ' .. cmd)
  check(cmd:find("sess1", 1, true) ~= nil, 'the clear command carries the session id')
end)

test('token limit: zero clears the limit', function()
  local dir = fixture_dir('clear-zero')
  local calls, ok, err = submit(dir, '0')
  check(ok, 'accept runs without error: ' .. tostring(err))
  check(#calls == 1, 'one set-token-limit shell-out')
  local cmd = calls[1] or ''
  check(cmd:find('set-token-limit --clear 2>&1', 1, true) ~= nil,
    'zero clears, got ' .. cmd)
end)

test('token limit: a spaces-only input clears the limit', function()
  local dir = fixture_dir('clear-spaces')
  local calls, ok, err = submit(dir, '   ')
  check(ok, 'accept runs without error: ' .. tostring(err))
  check(#calls == 1, 'one set-token-limit shell-out')
  local cmd = calls[1] or ''
  check(cmd:find('set-token-limit --clear 2>&1', 1, true) ~= nil,
    'spaces only clears, got ' .. cmd)
end)

test('token limit: Esc discards the input and runs no command', function()
  local dir = fixture_dir('cancel')
  local handle = nil
  local closed = false
  local calls, ok, err = with_stubbed_system(function()
    handle = T.keymap_gl(dir, false)
    if not handle then return end
    vim.api.nvim_buf_set_lines(handle.buf, 0, -1, false, { '80' })
    handle.cancel()
    closed = not vim.api.nvim_win_is_valid(handle.win)
  end)
  if handle and vim.api.nvim_win_is_valid(handle.win) then handle.cancel() end
  check(ok, 'cancel runs without error: ' .. tostring(err))
  check(closed, 'cancel closes the popup')
  check(#calls == 0, 'Esc runs no command')
end)

test('token limit: the input opens with the stored limit', function()
  local dir = fixture_dir('prefill-open')
  write_file(dir .. '/token_limit.txt', '80\n')
  local handle = nil
  local line = nil
  local calls, ok, err = with_stubbed_system(function()
    handle = T.keymap_gl(dir, true)
    if not handle then return end
    line = vim.api.nvim_buf_get_lines(handle.buf, 0, -1, false)[1]
    handle.cancel()
  end)
  if handle and vim.api.nvim_win_is_valid(handle.win) then handle.cancel() end
  check(ok, 'the keybinding runs without error: ' .. tostring(err))
  check(line == '80', 'the popup starts with the stored limit, got ' .. tostring(line))
  check(#calls == 0, 'opening the input runs no command')
end)

test('token limit: the input opens empty when no limit is stored', function()
  local dir = fixture_dir('prefill-none')
  write_file(dir .. '/token_limit.txt', '')
  local handle = nil
  local line = nil
  local calls, ok, err = with_stubbed_system(function()
    handle = T.keymap_gl(dir, false)
    if not handle then return end
    line = vim.api.nvim_buf_get_lines(handle.buf, 0, -1, false)[1]
    handle.cancel()
  end)
  if handle and vim.api.nvim_win_is_valid(handle.win) then handle.cancel() end
  check(ok, 'the keybinding runs without error: ' .. tostring(err))
  check(line == '', 'the popup starts empty, got ' .. tostring(line))
  check(#calls == 0, 'opening the input runs no command')
end)

test('token limit: the input popup carries a title with the range and clear rule', function()
  local dir = fixture_dir('title')
  local handle = nil
  local title = nil
  local calls, ok, err = with_stubbed_system(function()
    handle = T.keymap_gl(dir, false)
    if not handle then return end
    local config = vim.api.nvim_win_get_config(handle.win)
    local chunks = {}
    for _, chunk in ipairs(config.title or {}) do
      chunks[#chunks + 1] = chunk[1]
    end
    title = table.concat(chunks)
    handle.cancel()
  end)
  if handle and vim.api.nvim_win_is_valid(handle.win) then handle.cancel() end
  check(ok, 'the keybinding runs without error: ' .. tostring(err))
  check(title ~= nil and title:find('Token usage limit (1-100; empty clears)', 1, true) ~= nil,
    'the title names the popup and the rules, got ' .. tostring(title))
  check(title ~= nil and title:find('Esc cancel', 1, true) ~= nil,
    'the title shows the key hint, got ' .. tostring(title))
  check(#calls == 0, 'opening the input runs no command')
end)

test('token limit: the prefill helper reads token_limit.txt', function()
  local dir = fixture_dir('prefill-read')
  write_file(dir .. '/token_limit.txt', '80')
  check(T.session_token_limit(dir) == '80', 'returns the stored limit')

  write_file(dir .. '/token_limit.txt', ' 42\n')
  check(T.session_token_limit(dir) == '42', 'returns the trimmed digits')

  write_file(dir .. '/token_limit.txt', '')
  check(T.session_token_limit(dir) == nil, 'nil when the file is empty')

  write_file(dir .. '/token_limit.txt', 'eighty')
  check(T.session_token_limit(dir) == nil, 'nil when the content is not digits')

  write_file(dir .. '/token_limit.txt', '0')
  check(T.session_token_limit(dir) == nil, 'nil when the value is below 1')

  write_file(dir .. '/token_limit.txt', '101')
  check(T.session_token_limit(dir) == nil, 'nil when the value is above 100')

  write_file(dir .. '/token_limit.txt', '999')
  check(T.session_token_limit(dir) == nil, 'nil when the value is far above 100')

  vim.fn.delete(dir .. '/token_limit.txt')
  check(T.session_token_limit(dir) == nil, 'nil when the file is absent')
  check(T.session_token_limit(nil) == nil, 'nil without a session directory')
end)

test('token limit: the handler needs the session info', function()
  local orig_notify = vim.notify
  local orig_exe = M.exe_path
  local orig_session = M.session_id
  local seen = {}
  vim.notify = function(msg) seen[#seen + 1] = msg end
  M.exe_path = nil
  M.session_id = nil
  local handle = T.keymap_gl(tmp_dir, false)
  vim.notify = orig_notify
  M.exe_path = orig_exe
  M.session_id = orig_session
  check(handle == nil, 'no popup without the session info')
  check(seen[1] == 'Session info not available', 'the failure is reported, got ' .. tostring(seen[1]))
end)

test('usage status: no limit leaves the usage text unchanged', function()
  check(T.usage_with_limit('10% used, resets in 2h 13m', '') == '10% used, resets in 2h 13m',
    'empty limit keeps the plain text')
  check(T.usage_with_limit('10% used, resets in 2h 13m', nil) == '10% used, resets in 2h 13m',
    'nil limit keeps the plain text')
end)

test('usage status: the limit follows the usage percentage', function()
  check(T.usage_with_limit('10% used, resets in 2h 13m', '80') == '10%/80% used, resets in 2h 13m',
    'limit beside the percentage')
  check(T.usage_with_limit('100% used, resets in 5m', '100') == '100%/100% used, resets in 5m',
    'limit 100 at 100 percent')
end)

test('usage status: the OpenAI rate-limited prefix keeps its position', function()
  check(T.usage_with_limit('⚠ RATE LIMITED — 85% used, resets in 1h', '80')
      == '⚠ RATE LIMITED — 85%/80% used, resets in 1h',
    'prefix stays in front of the percentage')
end)

test('usage status: text with no percentage is unchanged', function()
  check(T.usage_with_limit('no usage data', '80') == 'no usage data',
    'text without a percentage is unchanged')
  check(T.usage_with_limit('', '80') == '', 'empty usage text stays empty')
  check(T.usage_with_limit(nil, '80') == '', 'nil usage text becomes empty')
end)
