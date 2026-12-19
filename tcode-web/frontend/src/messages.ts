import { html, nothing, type TemplateResult } from 'lit';
import { unsafeHTML } from 'lit/directives/unsafe-html.js';

import { mediaUrl, type MediaTarget } from './api.ts';
import { renderMarkdownToHtml } from './markdown.ts';
import { formatTimestamp, prettyJson } from './formatting.ts';
import { hrefForRoute } from './router.ts';
import { TimelineStore } from './timeline-store.ts';
import {
  formatTokenFooter,
  renderCollapsedExpandableRow,
  renderExpandedExpandableRow,
  renderExpandedRowAction,
  renderExpandedSubagentBody,
  renderExpandedToolBody,
  renderSubagentFooterContent,
  renderToolFooterContent,
  rowStatusIndicator,
  subagentDetailRoute,
  subagentRowTitle,
  toolDetailRoute,
  toolRowTitle,
} from './timeline-render-helpers.ts';
import type {
  AssistantTimelineItem,
  RawStreamEvent,
  RawTimelineItem,
  SignalTimelineItem,
  SubagentTimelineItem,
  SystemTimelineItem,
  TimelineItem,
  ToolTimelineItem,
  UserTimelineItem,
  WireMessageEnvelope,
} from './types.ts';

export interface SystemNotification {
  createdAt: number | null;
  level: string | null;
  message: string;
}

function asRecord(value: unknown): Record<string, unknown> | null {
  if (typeof value === 'object' && value !== null && !Array.isArray(value)) {
    return value as Record<string, unknown>;
  }

  return null;
}

function asString(value: unknown): string | null {
  return typeof value === 'string' ? value : null;
}

function asNumber(value: unknown): number | null {
  return typeof value === 'number' ? value : null;
}

function taggedPayload(value: unknown): [string, Record<string, unknown>] | null {
  const record = asRecord(value);
  if (!record) {
    return null;
  }

  // Envelope shape: {"id": <number>, "msg": {"Variant": {...}}}. Detected
  // first so a legacy single-key line whose only key happens to be "msg" is
  // never misread as an envelope.
  const msg = asRecord(record.msg);
  if (msg) {
    const entries = Object.entries(msg);
    if (entries.length !== 1) {
      return null;
    }

    const [variant, payload] = entries[0];
    const payloadRecord = asRecord(payload);
    const id = asNumber(record.id);
    if (!payloadRecord || id === null) {
      return null;
    }

    // Normalize: expose the envelope id to handlers as payload.msg_id.
    payloadRecord.msg_id = id;
    return [variant, payloadRecord];
  }

  // Legacy shape: single top-level variant key, e.g. {"Variant": {...}}.
  const entries = Object.entries(record);
  if (entries.length !== 1) {
    return null;
  }

  const [variant, payload] = entries[0];
  const payloadRecord = asRecord(payload);
  if (!payloadRecord) {
    return null;
  }

  return [variant, payloadRecord];
}

export function parseStreamLine(rawText: string): RawStreamEvent | null {
  const trimmed = rawText.trim();
  if (!trimmed || trimmed === 'keepalive') {
    return null;
  }

  try {
    const rawJson = JSON.parse(rawText) as unknown;
    const tagged = taggedPayload(rawJson);
    const wire: WireMessageEnvelope | null = tagged
      ? {
          variant: tagged[0],
          payload: tagged[1],
          raw: rawJson,
          rawText,
        }
      : null;

    return {
      rawText,
      rawJson,
      wire,
    };
  } catch {
    return {
      rawText,
      rawJson: rawText,
      wire: null,
    };
  }
}

function createAssistant(id: string, msgId: number | null): AssistantTimelineItem {
  return {
    id,
    revision: 0,
    kind: 'assistant',
    msgId,
    mediaOnly: false,
    createdAt: null,
    contentBlocks: [],
    thinking: '',
    endStatus: null,
    error: null,
    inputTokens: null,
    outputTokens: null,
    reasoningTokens: null,
    cacheCreationTokens: null,
    cacheReadTokens: null,
  };
}

function createTool(toolCallId: string): ToolTimelineItem {
  return {
    id: `tool:${toolCallId}`,
    revision: 0,
    kind: 'tool',
    msgId: null,
    toolCallId,
    createdAt: null,
    toolName: '',
    toolArgs: '',
    output: '',
    endStatus: null,
    inputTokens: null,
    outputTokens: null,
    permissionState: null,
    media: [],
  };
}

function createSubagent(conversationId: string): SubagentTimelineItem {
  return {
    id: `subagent:${conversationId}`,
    revision: 0,
    kind: 'subagent',
    msgId: null,
    toolCallId: null,
    conversationId,
    createdAt: null,
    description: '',
    input: '',
    response: '',
    endStatus: null,
    inputTokens: null,
    outputTokens: null,
    cacheCreationTokens: null,
    cacheReadTokens: null,
    permissionState: null,
  };
}

function createPendingSubagent(pendingKey: string): SubagentTimelineItem {
  return {
    ...createSubagent(`pending:${pendingKey}`),
    id: `subagent:pending:${pendingKey}`,
    pending: true,
  };
}

function createRawItem(store: TimelineStore, event: RawStreamEvent, label: string): RawTimelineItem {
  return {
    id: `raw:${store.nextSequence()}`,
    revision: 0,
    kind: 'raw',
    createdAt: null,
    label,
    rawText: event.rawText,
    rawJson: event.rawJson,
  };
}

function createSignal(store: TimelineStore, label: string, details = ''): SignalTimelineItem {
  return {
    id: `signal:${store.nextSequence()}`,
    revision: 0,
    kind: 'signal',
    label,
    details,
  };
}

function shouldRenderTimelineItem(item: TimelineItem): boolean {
  if (item.kind === 'signal' || item.kind === 'system') {
    return false;
  }

  if (item.kind !== 'assistant') {
    return true;
  }

  return Boolean(
    (item.contentBlocks.some((b) => (b.kind === 'text' && b.text.trim()) || b.kind === 'image')) ||
    item.thinking.trim() ||
    item.rateLimit ||
    item.error,
  );
}

interface PendingSubagentInput {
  msgId: number | null;
  toolCallId: string | null;
  toolCallIndex: number | null;
  createdAt: number | null;
  description: string;
  input: string;
}

function hasFinishedStatus(value: string | null | undefined): boolean {
  return Boolean(value?.trim());
}

function timelineItemHasActiveWork(item: TimelineItem): boolean {
  switch (item.kind) {
    case 'assistant':
      return !item.mediaOnly && !hasFinishedStatus(item.endStatus);
    case 'tool':
      return !hasFinishedStatus(item.endStatus) || item.permissionState === 'waiting';
    case 'subagent':
      return item.pending === true || !hasFinishedStatus(item.endStatus) || item.permissionState === 'waiting';
    default:
      return false;
  }
}

export class ConversationTimelineBuilder {
  readonly store = new TimelineStore();

  private itemIds: string[] = [];
  private visibleItems: TimelineItem[] = [];
  private tools = new Map<string, string>();
  private toolCallIdByIndex = new Map<number, string>();
  private subagents = new Map<string, string>();
  private subagentIdByToolCall = new Map<string, string>();
  private subagentIdByToolIndex = new Map<number, string>();
  private pendingSubagentInputByKey = new Map<string, PendingSubagentInput>();
  private pendingSubagentIdByKey = new Map<string, string>();
  private pendingSubagentKeyByToolIndex = new Map<number, string>();
  private orphanPendingSubagentKey: string | null = null;
  private visibleSet = new Set<string>();

  get timeline(): TimelineItem[] {
    return this.visibleItems;
  }

  hasActiveWork(): boolean {
    const activeAssistantId = this.store.getActiveAssistantId();
    const activeAssistant = activeAssistantId ? this.store.getItem(activeAssistantId) : undefined;
    if (activeAssistant && timelineItemHasActiveWork(activeAssistant)) {
      return true;
    }

    return this.store.getVisibleItems().some((item) => timelineItemHasActiveWork(item));
  }

  reset(): void {
    this.itemIds = [];
    this.visibleItems.splice(0);
    this.tools = new Map<string, string>();
    this.toolCallIdByIndex = new Map<number, string>();
    this.subagents = new Map<string, string>();
    this.subagentIdByToolCall = new Map<string, string>();
    this.subagentIdByToolIndex = new Map<number, string>();
    this.pendingSubagentInputByKey = new Map<string, PendingSubagentInput>();
    this.pendingSubagentIdByKey = new Map<string, string>();
    this.pendingSubagentKeyByToolIndex = new Map<number, string>();
    this.orphanPendingSubagentKey = null;
    this.visibleSet = new Set<string>();
    this.store.reset();
  }

  appendEvent(event: RawStreamEvent): TimelineItem[] {
    return this.appendEvents([event]);
  }

  appendEvents(events: RawStreamEvent[]): TimelineItem[] {
    this.store.batch({ layoutMayChange: true }, () => {
      for (const event of events) {
        this.appendEventInBatch(event);
      }
    });

    this.syncVisibleItemsFromStore();
    return this.visibleItems;
  }

  private appendEventInBatch(event: RawStreamEvent): void {
      const wire = event.wire;
      if (!wire) {
        this.addItem(createRawItem(this.store, event, 'Raw event'));
        return;
      }

      const { variant, payload } = wire;

      switch (variant) {
        case 'UserMessage': {
          const msgId = asNumber(payload.msg_id);
          const mediaFilenames: string[] = 
            (Array.isArray(payload.media_filenames) ? payload.media_filenames : 
             Array.isArray(payload.images) ? payload.images : 
             []) as string[];
          const media = mediaFilenames.map((filename: string) => ({
            relative_path: filename,
            media_type: mediaTypeFromFilename(filename),
          }));
          const item: UserTimelineItem = {
            id: msgId !== null ? `user:${msgId}` : this.store.nextSequenceId('user'),
            revision: 0,
            kind: 'user',
            msgId,
            createdAt: asNumber(payload.created_at),
            content: asString(payload.content) ?? '',
            media,
          };
          this.addItem(item);
          break;
        }
        case 'AssistantMessageStart': {
          // The parent LLM only starts a new turn after every tool call from
          // the previous turn has finished. A pending subagent left here failed
          // before SubAgentStart/SubAgentContinue (for example a
          // continue_subagent call with an unknown conversation id).
          this.finalizePendingSubagents('Failed');
          const msgId = asNumber(payload.msg_id);
          const id = msgId !== null ? `assistant:${msgId}` : this.store.nextSequenceId('assistant');
          const item = createAssistant(id, msgId);
          item.createdAt = asNumber(payload.created_at);
          this.addItem(item, false);
          this.store.setActiveAssistantId(id);
          break;
        }
        case 'AssistantMessageChunk': {
          const id = this.ensureActiveAssistantId();
          this.updateAssistant(id, (item) => {
            item.msgId ??= asNumber(payload.msg_id);
            const chunk = asString(payload.content) ?? '';
            const lastBlock = item.contentBlocks.at(-1);
            if (lastBlock && lastBlock.kind === 'text') {
              lastBlock.text += chunk;
            } else {
              item.contentBlocks.push({ kind: 'text', text: chunk });
            }
          });
          this.store.setActiveAssistantId(id);
          break;
        }
        case 'AssistantThinkingChunk': {
          const id = this.ensureActiveAssistantId();
          this.updateAssistant(id, (item) => {
            item.msgId ??= asNumber(payload.msg_id);
            item.thinking += asString(payload.content) ?? '';
          });
          this.store.setActiveAssistantId(id);
          break;
        }
        case 'AssistantMessageEnd': {
          const id = this.ensureActiveAssistantId();
          this.updateAssistant(id, (item) => {
            item.msgId ??= asNumber(payload.msg_id);
            item.endStatus = asString(payload.end_status);
            item.error = asString(payload.error);
            item.inputTokens = asNumber(payload.input_tokens);
            item.outputTokens = asNumber(payload.output_tokens);
            item.reasoningTokens = asNumber(payload.reasoning_tokens);
            item.cacheCreationTokens = asNumber(payload.cache_creation_input_tokens);
            item.cacheReadTokens = asNumber(payload.cache_read_input_tokens);
          });
          this.store.setActiveAssistantId(null);
          break;
        }
        case 'AssistantToolCallStart': {
          const toolCallId = asString(payload.tool_call_id);
          const toolCallIndex = asNumber(payload.tool_call_index);
          if (!toolCallId) {
            this.addItem(createRawItem(this.store, event, variant));
            break;
          }

          const id = this.getOrCreateToolId(toolCallId);
          this.updateTool(id, (item) => {
            item.msgId = asNumber(payload.msg_id);
            item.createdAt = asNumber(payload.created_at);
            item.toolName = asString(payload.tool_name) ?? item.toolName;
          });
          if (toolCallIndex !== null) {
            this.toolCallIdByIndex.set(toolCallIndex, toolCallId);
          }
          break;
        }
        case 'AssistantToolCallArgChunk': {
          const index = asNumber(payload.tool_call_index);
          const toolCallId = index !== null ? this.toolCallIdByIndex.get(index) : null;
          if (!toolCallId) {
            this.addItem(createRawItem(this.store, event, variant));
            break;
          }

          const id = this.getOrCreateToolId(toolCallId);
          this.updateTool(id, (item) => {
            item.toolName = asString(payload.tool_name) ?? item.toolName;
            item.toolArgs += asString(payload.content) ?? '';
          });
          break;
        }
        case 'ToolMessageStart': {
          const toolCallId = asString(payload.tool_call_id);
          if (!toolCallId) {
            this.addItem(createRawItem(this.store, event, variant));
            break;
          }

          const id = this.getOrCreateToolId(toolCallId);
          this.updateTool(id, (item) => {
            item.msgId = asNumber(payload.msg_id);
            item.createdAt = asNumber(payload.created_at);
            item.toolName = asString(payload.tool_name) ?? item.toolName;
            item.toolArgs = asString(payload.tool_args) ?? item.toolArgs;
          });
          break;
        }
        case 'ToolOutputChunk': {
          const toolCallId = asString(payload.tool_call_id);
          if (!toolCallId) {
            this.addItem(createRawItem(this.store, event, variant));
            break;
          }

          const id = this.getOrCreateToolId(toolCallId);
          this.updateTool(id, (item) => {
            item.toolName = asString(payload.tool_name) ?? item.toolName;
            const content = payload.content;
            if (typeof content === 'string') {
              item.output += content;
            } else if (typeof content === 'object' && content !== null && !Array.isArray(content)) {
              const mediaObj = content as { relative_path?: string; media_type?: string };
              if (mediaObj.relative_path && mediaObj.media_type) {
                item.media = [...item.media, { relative_path: mediaObj.relative_path, media_type: mediaObj.media_type }];
              }
            }
          });
          break;
        }
        case 'ToolMessageEnd': {
          const toolCallId = asString(payload.tool_call_id);
          if (!toolCallId) {
            this.addItem(createRawItem(this.store, event, variant));
            break;
          }

          const pendingSubagentId = this.findPendingSubagentId(toolCallId, null);
          if (pendingSubagentId) {
            this.finishPendingSubagent(pendingSubagentId, asString(payload.end_status) ?? 'Failed');
            break;
          }

          const id = this.getOrCreateToolId(toolCallId);
          this.updateTool(id, (item) => {
            item.msgId = asNumber(payload.msg_id);
            item.endStatus = asString(payload.end_status);
            if (item.permissionState === 'waiting') {
              item.permissionState = null;
            }
            item.inputTokens = asNumber(payload.input_tokens);
            item.outputTokens = asNumber(payload.output_tokens);
          });
          break;
        }
        case 'SubAgentInputStart': {
          const conversationId = asString(payload.conversation_id);
          const toolCallId = asString(payload.tool_call_id);
          const toolCallIndex = asNumber(payload.tool_call_index);
          const pendingInput: PendingSubagentInput = {
            msgId: asNumber(payload.msg_id),
            toolCallId,
            toolCallIndex,
            createdAt: asNumber(payload.created_at),
            description: asString(payload.tool_name) ?? '',
            input: '',
          };

          if (conversationId) {
            const id = this.getOrCreateSubagentId(conversationId);
            this.updateSubagent(id, (item) => {
              item.msgId = pendingInput.msgId;
              item.toolCallId = toolCallId ?? item.toolCallId;
              item.createdAt = pendingInput.createdAt;
              item.description = pendingInput.description || item.description;
              item.endStatus = null;
              item.permissionState = null;
              item.pending = false;
            });
            this.recordSubagentLookup(id, toolCallId, toolCallIndex);
            break;
          }

          const pendingKey = this.pendingSubagentKey(toolCallId, toolCallIndex);
          const id = this.getOrCreatePendingSubagentId(pendingKey);
          this.pendingSubagentInputByKey.set(pendingKey, pendingInput);
          this.updateSubagent(id, (item) => {
            item.msgId = pendingInput.msgId;
            item.toolCallId = toolCallId ?? item.toolCallId;
            item.createdAt = pendingInput.createdAt;
            item.description = pendingInput.description || item.description;
            item.pending = true;
          });
          this.recordPendingSubagentLookup(pendingKey, id, toolCallId, toolCallIndex);
          break;
        }
        case 'SubAgentInputChunk': {
          const conversationId = asString(payload.conversation_id);
          const toolCallId = asString(payload.tool_call_id);
          const toolCallIndex = asNumber(payload.tool_call_index);
          const content = asString(payload.content) ?? '';

          if (conversationId) {
            const id = this.getOrCreateSubagentId(conversationId);
            this.updateSubagent(id, (item) => {
              item.msgId ??= asNumber(payload.msg_id);
              item.toolCallId = toolCallId ?? item.toolCallId;
              item.description = asString(payload.tool_name) ?? item.description;
              item.input += content;
              item.endStatus = null;
              item.permissionState = null;
              item.pending = false;
            });
            this.recordSubagentLookup(id, toolCallId, toolCallIndex);
            break;
          }

          const existingSubagentId = this.findSubagentId(toolCallId, toolCallIndex);
          if (existingSubagentId && !this.isPendingSubagentId(existingSubagentId)) {
            this.updateSubagent(existingSubagentId, (item) => {
              item.msgId ??= asNumber(payload.msg_id);
              item.toolCallId = toolCallId ?? item.toolCallId;
              item.description = asString(payload.tool_name) ?? item.description;
              item.input += content;
              item.endStatus = null;
              item.permissionState = null;
              item.pending = false;
            });
            this.recordSubagentLookup(existingSubagentId, toolCallId, toolCallIndex);
            break;
          }

          const pendingKey = this.pendingSubagentKey(toolCallId, toolCallIndex);
          const id = this.getOrCreatePendingSubagentId(pendingKey);
          const pending = this.pendingSubagentInputByKey.get(pendingKey) ?? {
            msgId: null,
            toolCallId,
            toolCallIndex,
            createdAt: null,
            description: '',
            input: '',
          };
          pending.msgId ??= asNumber(payload.msg_id);
          pending.toolCallId = toolCallId ?? pending.toolCallId;
          pending.toolCallIndex = toolCallIndex ?? pending.toolCallIndex;
          pending.description = asString(payload.tool_name) ?? pending.description;
          pending.input += content;
          this.pendingSubagentInputByKey.set(pendingKey, pending);
          this.updateSubagent(id, (item) => {
            item.msgId ??= pending.msgId;
            item.toolCallId = pending.toolCallId ?? item.toolCallId;
            item.createdAt = pending.createdAt ?? item.createdAt;
            item.description = pending.description || item.description;
            item.input += content;
            item.pending = true;
          });
          this.recordPendingSubagentLookup(pendingKey, id, pending.toolCallId, pending.toolCallIndex);
          break;
        }
        case 'SubAgentStart':
        case 'SubAgentContinue': {
          const conversationId = asString(payload.conversation_id);
          const toolCallId = asString(payload.tool_call_id);
          const toolCallIndex = asNumber(payload.tool_call_index);
          if (!conversationId) {
            this.addItem(createRawItem(this.store, event, variant));
            break;
          }

          const pendingId = this.findPendingSubagentId(toolCallId, toolCallIndex);
          const existingId = this.subagents.get(conversationId);
          const id = existingId ?? pendingId ?? this.getOrCreateSubagentId(conversationId);
          const pendingSnapshot = pendingId ? this.subagentSnapshot(pendingId) : null;
          if (existingId && pendingId && existingId !== pendingId) {
            this.updateSubagent(pendingId, (item) => {
              item.pending = false;
            });
            this.hideSubagentItem(pendingId);
          } else if (pendingId && !existingId) {
            this.subagents.set(conversationId, pendingId);
          }

          this.updateSubagent(id, (item) => {
            item.msgId = asNumber(payload.msg_id) ?? pendingSnapshot?.msgId ?? item.msgId;
            item.toolCallId = toolCallId ?? pendingSnapshot?.toolCallId ?? item.toolCallId;
            item.conversationId = conversationId;
            item.createdAt = pendingSnapshot?.createdAt ?? item.createdAt;
            item.description = asString(payload.description) ?? pendingSnapshot?.description ?? item.description;
            item.input = this.mergeSubagentInput(item.input, pendingSnapshot?.input ?? '');
            item.endStatus = null;
            item.permissionState = null;
            item.pending = false;
          });
          if (pendingId) {
            this.clearPendingSubagent(pendingId);
          }
          this.recordSubagentLookup(id, toolCallId ?? pendingSnapshot?.toolCallId ?? null, toolCallIndex ?? pendingSnapshot?.toolCallIndex ?? null);
          break;
        }
        case 'SubAgentTurnEnd':
        case 'SubAgentEnd': {
          const conversationId = asString(payload.conversation_id);
          if (!conversationId) {
            this.addItem(createRawItem(this.store, event, variant));
            break;
          }

          const id = this.getOrCreateSubagentId(conversationId);
          this.updateSubagent(id, (item) => {
            item.msgId = asNumber(payload.msg_id);
            item.response = asString(payload.response) ?? item.response;
            item.endStatus = asString(payload.end_status);
            if (item.permissionState === 'waiting') {
              item.permissionState = null;
            }
            item.pending = false;
            item.inputTokens = asNumber(payload.input_tokens);
            item.outputTokens = asNumber(payload.output_tokens);
            item.cacheCreationTokens = asNumber(payload.cache_creation_input_tokens) ?? item.cacheCreationTokens;
            item.cacheReadTokens = asNumber(payload.cache_read_input_tokens) ?? item.cacheReadTokens;
          });
          break;
        }
        case 'SystemMessage': {
          const item: SystemTimelineItem = {
            id: this.store.nextSequenceId('system'),
            revision: 0,
            kind: 'system',
            msgId: asNumber(payload.msg_id),
            createdAt: asNumber(payload.created_at),
            level: asString(payload.level) ?? 'Info',
            message: asString(payload.message) ?? '',
          };
          this.addItem(item, false);
          break;
        }
        case 'ToolRequestPermission': {
          const toolCallId = asString(payload.tool_call_id);
          const id = toolCallId ? this.getOrCreateToolId(toolCallId) : undefined;
          if (id) {
            this.updateTool(id, (item) => {
              item.permissionState = 'waiting';
            });
          } else {
            this.addItem(createSignal(this.store, 'Tool waiting for permission', toolCallId ?? ''), false);
          }
          break;
        }
        case 'ToolPermissionApproved': {
          const toolCallId = asString(payload.tool_call_id);
          const id = toolCallId ? this.tools.get(toolCallId) : undefined;
          if (id) {
            this.updateTool(id, (item) => {
              item.permissionState = 'approved';
            });
          } else {
            this.addItem(createSignal(this.store, 'Tool permission approved', toolCallId ?? ''), false);
          }
          break;
        }
        case 'SubAgentWaitingPermission': {
          const conversationId = asString(payload.conversation_id);
          if (conversationId) {
            const id = this.getOrCreateSubagentId(conversationId);
            this.updateSubagent(id, (item) => {
              item.endStatus = null;
              item.permissionState = 'waiting';
              item.pending = false;
            });
          } else {
            this.addItem(createRawItem(this.store, event, variant));
          }
          break;
        }
        case 'SubAgentPermissionApproved': {
          const conversationId = asString(payload.conversation_id);
          if (conversationId) {
            const id = this.getOrCreateSubagentId(conversationId);
            this.updateSubagent(id, (item) => {
              item.permissionState = 'approved';
            });
          } else {
            this.addItem(createRawItem(this.store, event, variant));
          }
          break;
        }
        case 'SubAgentPermissionDenied': {
          const conversationId = asString(payload.conversation_id);
          if (conversationId) {
            const id = this.getOrCreateSubagentId(conversationId);
            this.updateSubagent(id, (item) => {
              item.permissionState = null;
              item.endStatus = null;
              item.pending = false;
            });
          } else {
            this.addItem(createRawItem(this.store, event, variant));
          }
          break;
        }
        case 'PermissionUpdated':
          this.addItem(createSignal(this.store, 'Permission state updated'), false);
          break;
        case 'AssistantRequestEnd':
          this.addItem(createSignal(this.store, 'Assistant requested conversation end'), false);
          break;
        case 'UserRequestEnd':
          this.addItem(createSignal(this.store, 'User requested conversation end', asString(payload.conversation_id) ?? ''), false);
          break;
        case 'ToolCallResolved':
          this.addItem(createSignal(this.store, 'Tool call resolved', asString(payload.tool_call_id) ?? ''), false);
          break;
        case 'AggregateTokenUpdate':
          this.addItem(createSignal(this.store, 'Aggregate tokens updated'), false);
          break;
        case 'SubAgentTokenRollup':
          this.addItem(createSignal(this.store, 'Subagent token rollup recorded'), false);
          break;
        case 'AssistantMediaGenerating': {
          const id = this.ensureMediaAssistantId();
          this.updateAssistant(id, (item) => {
            item.msgId ??= asNumber(payload.msg_id);
            const imageId = asString(payload.media_id);
            item.contentBlocks.push({
              kind: 'image',
              imageId,
              pending: true,
            });
          });
          this.store.setActiveAssistantId(id);
          break;
        }

        case 'AssistantMediaOutput': {
          const id = this.ensureMediaAssistantId();
          const imageId = asString(payload.media_id);
          const endStatus = payload.end_status as string | undefined;
          const imgData = payload.media as { relative_path: string; media_type: string } | undefined;
          if (imgData) {
            this.updateAssistant(id, (item) => {
              item.msgId ??= asNumber(payload.msg_id);
              for (let i = item.contentBlocks.length - 1; i >= 0; i--) {
                const block = item.contentBlocks[i];
                if (block?.kind === 'image' && block.imageId === imageId && block.pending) {
                  block.pending = false;
                  block.image = { relative_path: imgData.relative_path, media_type: imgData.media_type };
                  break;
                }
              }
            });
          } else if (endStatus === 'Failed') {
            this.updateAssistant(id, (item) => {
              item.msgId ??= asNumber(payload.msg_id);
              for (let i = item.contentBlocks.length - 1; i >= 0; i--) {
                const block = item.contentBlocks[i];
                if (block?.kind === 'image' && block.imageId === imageId && block.pending) {
                  block.pending = false;
                  block.failed = true;
                  break;
                }
              }
            });
          }
          this.store.setActiveAssistantId(id);
          break;
        }
        case 'LLMRetry': {
          const id = this.store.getActiveAssistantId();
          if (id) {
            this.updateAssistant(id, (item) => {
              item.retry = {
                attempt: asNumber(payload.attempt) ?? 1,
                maxRetries: asNumber(payload.max_retries) ?? 0,
                reason: asString(payload.reason) ?? 'unknown error',
              };
            });
          } else {
            this.addItem(createSignal(this.store, 'LLM retry', `${payload.attempt}/${payload.max_retries}: ${payload.reason}`), false);
          }
          break;
        }
        case 'LLMRateLimited': {
          const id = this.ensureActiveAssistantId();
          this.updateAssistant(id, (item) => {
            item.rateLimit = {
              reason: asString(payload.reason) ?? 'unknown error',
              resetAtEpochSecs: asNumber(payload.reset_at_epoch_secs) ?? 0,
              waitSecs: asNumber(payload.wait_secs) ?? 0,
            };
          });
          break;
        }
        // The wait ended; the transcript line it produced stays as written.
        case 'LLMRateLimitResumed':
          break;
        default:
          this.addItem(createRawItem(this.store, event, variant));
          break;
      }
  }

  private addItem(item: TimelineItem, visible = true): void {
    if (this.store.hasItem(item.id)) {
      return;
    }

    this.itemIds.push(item.id);
    this.store.addItem(item, { visible, layoutMayChange: visible });
    if (visible && shouldRenderTimelineItem(item)) {
      this.visibleSet.add(item.id);
    }
  }

  private ensureActiveAssistantId(): string {
    const activeId = this.store.getActiveAssistantId();
    if (activeId && this.store.hasItem(activeId)) {
      return activeId;
    }

    const id = this.store.nextSequenceId('assistant');
    const item = createAssistant(id, null);
    this.addItem(item, false);
    this.store.setActiveAssistantId(id);
    return id;
  }

  // Generated media arrives after the requesting assistant message has ended,
  // so it normally needs a new row. That row only displays media, which is why
  // it is marked as media-only (see timelineItemHasActiveWork).
  private ensureMediaAssistantId(): string {
    const activeId = this.store.getActiveAssistantId();
    if (activeId && this.store.hasItem(activeId)) {
      return activeId;
    }

    const id = this.ensureActiveAssistantId();
    this.updateAssistant(id, (item) => {
      item.mediaOnly = true;
    });
    return id;
  }

  private getOrCreateToolId(toolCallId: string): string {
    const existing = this.tools.get(toolCallId);
    if (existing) {
      return existing;
    }

    const item = createTool(toolCallId);
    this.tools.set(toolCallId, item.id);
    this.addItem(item);
    return item.id;
  }

  private getOrCreateSubagentId(conversationId: string): string {
    const existing = this.subagents.get(conversationId);
    if (existing) {
      return existing;
    }

    const item = createSubagent(conversationId);
    this.subagents.set(conversationId, item.id);
    this.addItem(item);
    return item.id;
  }

  private getOrCreatePendingSubagentId(pendingKey: string): string {
    const existing = this.pendingSubagentIdByKey.get(pendingKey);
    if (existing) {
      return existing;
    }

    const item = createPendingSubagent(pendingKey);
    this.pendingSubagentIdByKey.set(pendingKey, item.id);
    this.addItem(item);
    return item.id;
  }

  private pendingSubagentKey(toolCallId: string | null, toolCallIndex: number | null): string {
    if (toolCallIndex !== null) {
      const existing = this.pendingSubagentKeyByToolIndex.get(toolCallIndex);
      if (existing) {
        return existing;
      }
    }

    if (toolCallId) {
      return `tool:${toolCallId}`;
    }

    if (toolCallIndex !== null) {
      const key = `index:${toolCallIndex}`;
      this.pendingSubagentKeyByToolIndex.set(toolCallIndex, key);
      return key;
    }

    this.orphanPendingSubagentKey ??= `orphan:${this.store.nextSequence()}`;
    return this.orphanPendingSubagentKey;
  }

  private recordPendingSubagentLookup(
    pendingKey: string,
    id: string,
    toolCallId: string | null,
    toolCallIndex: number | null,
  ): void {
    this.pendingSubagentIdByKey.set(pendingKey, id);
    if (toolCallId) {
      this.subagentIdByToolCall.set(toolCallId, id);
    }
    if (toolCallIndex !== null) {
      this.pendingSubagentKeyByToolIndex.set(toolCallIndex, pendingKey);
      this.subagentIdByToolIndex.set(toolCallIndex, id);
    }
  }

  private recordSubagentLookup(id: string, toolCallId: string | null, toolCallIndex: number | null): void {
    if (toolCallId) {
      this.subagentIdByToolCall.set(toolCallId, id);
    }
    if (toolCallIndex !== null) {
      this.subagentIdByToolIndex.set(toolCallIndex, id);
    }
  }

  private findSubagentId(toolCallId: string | null, toolCallIndex: number | null): string | undefined {
    const candidates = [
      toolCallId ? this.subagentIdByToolCall.get(toolCallId) : undefined,
      toolCallIndex !== null ? this.subagentIdByToolIndex.get(toolCallIndex) : undefined,
    ];
    return candidates.find((id): id is string => Boolean(id));
  }

  private findPendingSubagentId(toolCallId: string | null, toolCallIndex: number | null): string | undefined {
    const id = this.findSubagentId(toolCallId, toolCallIndex);
    return id && this.isPendingSubagentId(id) ? id : undefined;
  }

  private isPendingSubagentId(id: string): boolean {
    const item = this.store.getItem(id);
    return item?.kind === 'subagent' && item.pending === true;
  }

  private subagentSnapshot(id: string): PendingSubagentInput | null {
    const item = this.store.getItem(id);
    if (item?.kind !== 'subagent') {
      return null;
    }

    const pending = this.pendingSubagentInputForId(id);
    return {
      msgId: item.msgId ?? pending?.msgId ?? null,
      toolCallId: item.toolCallId ?? pending?.toolCallId ?? null,
      toolCallIndex: pending?.toolCallIndex ?? null,
      createdAt: item.createdAt ?? pending?.createdAt ?? null,
      description: item.description || pending?.description || '',
      input: item.input || pending?.input || '',
    };
  }

  private pendingSubagentInputForId(id: string): PendingSubagentInput | undefined {
    for (const [key, pendingId] of this.pendingSubagentIdByKey) {
      if (pendingId === id) {
        return this.pendingSubagentInputByKey.get(key);
      }
    }
    return undefined;
  }

  private mergeSubagentInput(existingInput: string, pendingInput: string): string {
    if (!pendingInput || existingInput === pendingInput) {
      return existingInput;
    }
    if (!existingInput) {
      return pendingInput;
    }
    return `${existingInput}\n\n${pendingInput}`;
  }

  private hideSubagentItem(id: string): void {
    this.store.hideItem(id, { layoutMayChange: true });
    this.visibleSet.delete(id);
  }

  private finishPendingSubagent(id: string, endStatus: string): void {
    this.updateSubagent(id, (item) => {
      item.pending = false;
      item.endStatus = endStatus;
      item.permissionState = null;
    });
    this.clearPendingSubagent(id);
  }

  private finalizePendingSubagents(endStatus: string): void {
    for (const id of new Set(this.pendingSubagentIdByKey.values())) {
      this.finishPendingSubagent(id, endStatus);
    }
  }

  private clearPendingSubagent(id: string): void {
    const keysToDelete: string[] = [];
    for (const [key, pendingId] of this.pendingSubagentIdByKey) {
      if (pendingId === id) {
        keysToDelete.push(key);
      }
    }
    for (const key of keysToDelete) {
      this.pendingSubagentIdByKey.delete(key);
      this.pendingSubagentInputByKey.delete(key);
      for (const [toolCallIndex, indexKey] of this.pendingSubagentKeyByToolIndex) {
        if (indexKey === key) {
          this.pendingSubagentKeyByToolIndex.delete(toolCallIndex);
        }
      }
      if (this.orphanPendingSubagentKey === key) {
        this.orphanPendingSubagentKey = null;
      }
    }
    for (const [toolCallId, lookupId] of this.subagentIdByToolCall) {
      if (lookupId === id) {
        this.subagentIdByToolCall.delete(toolCallId);
      }
    }
    for (const [toolCallIndex, lookupId] of this.subagentIdByToolIndex) {
      if (lookupId === id) {
        this.subagentIdByToolIndex.delete(toolCallIndex);
      }
    }
  }

  private updateAssistant(id: string, mutator: (item: AssistantTimelineItem) => void): void {
    const wasVisible = this.visibleSet.has(id);
    this.store.updateItem(id, { layoutMayChange: true, visibleChange: wasVisible }, (item) => {
      if (item.kind === 'assistant') {
        mutator(item);
      }
    });
    this.syncItemVisibility(id);
  }

  private updateTool(id: string, mutator: (item: ToolTimelineItem) => void): void {
    this.store.updateItem(id, { layoutMayChange: true }, (item) => {
      if (item.kind === 'tool') {
        mutator(item);
      }
    });
  }

  private updateSubagent(id: string, mutator: (item: SubagentTimelineItem) => void): void {
    this.store.updateItem(id, { layoutMayChange: true }, (item) => {
      if (item.kind === 'subagent') {
        mutator(item);
      }
    });
  }

  private syncItemVisibility(id: string): void {
    const item = this.store.getItem(id);
    if (!item) {
      return;
    }

    const shouldRender = shouldRenderTimelineItem(item);
    const isVisible = this.visibleSet.has(id);

    if (shouldRender && !isVisible) {
      this.store.showItem(id, { index: this.visibleInsertIndex(id), layoutMayChange: true });
      this.visibleSet.add(id);
      return;
    }

    if (!shouldRender && isVisible) {
      this.store.hideItem(id, { layoutMayChange: true });
      this.visibleSet.delete(id);
    }
  }

  private visibleInsertIndex(id: string): number | undefined {
    const itemIndex = this.itemIds.indexOf(id);
    if (itemIndex === -1) {
      return undefined;
    }

    const visibleIds = this.store.getVisibleIds();
    for (let index = itemIndex - 1; index >= 0; index -= 1) {
      const previousId = this.itemIds[index];
      if (this.visibleSet.has(previousId)) {
        const visibleIndex = visibleIds.indexOf(previousId);
        return visibleIndex === -1 ? undefined : visibleIndex + 1;
      }
    }

    return 0;
  }

  private syncVisibleItemsFromStore(): void {
    this.visibleItems.splice(0, this.visibleItems.length, ...this.store.getVisibleItems());
  }
}

export function extractSystemNotification(event: RawStreamEvent): SystemNotification | null {
  const wire = event.wire;
  if (!wire || wire.variant !== 'SystemMessage') {
    return null;
  }

  return {
    createdAt: asNumber(wire.payload.created_at),
    level: asString(wire.payload.level),
    message: asString(wire.payload.message) ?? '',
  };
}

function statusBadge(status: string | null, flavor?: string): TemplateResult | typeof nothing {
  if (!status && !flavor) {
    return nothing;
  }

  const badgeLabel = status || flavor || '';
  const badgeFlavor = (status || flavor || '').toLowerCase();
  return html`<span class="pill pill-${badgeFlavor.replace(/[^a-z0-9]+/g, '-')}">${badgeLabel}</span>`;
}

export interface TimelineRenderContext {
  sessionId: string;
  currentSubagentId?: string;
  timelineStore?: TimelineStore;
  expandedSubagentIds?: ReadonlySet<string>;
  toggleSubagentExpansion?: (conversationId: string) => void;
  toggleTimelineItemExpansion?: (itemId: string) => void;
}

function toggleExpandedOnKeydown(event: KeyboardEvent, toggle: () => void): void {
  if (event.key !== 'Enter' && event.key !== ' ') {
    return;
  }

  event.preventDefault();
  toggle();
}

export const BROKEN_IMAGE_SVG = 'data:image/svg+xml,%3Csvg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100"%3E%3Crect fill="%23eee" width="100" height="100"/%3E%3Ctext x="50" y="55" text-anchor="middle" fill="%23999" font-size="14"%3EBroken%3C/text%3E%3C/svg%3E';

export function openLightbox(src: string): void {
  const previousFocus = document.activeElement as HTMLElement | null;
  const overlay = document.createElement('div');
  overlay.className = 'lightbox-overlay';
  overlay.setAttribute('role', 'dialog');
  overlay.setAttribute('aria-modal', 'true');
  overlay.setAttribute('aria-label', 'Image preview');
  overlay.setAttribute('tabindex', '-1');
  overlay.innerHTML = `<img src="${src}" class="lightbox-image" alt="Full size image">`;

  const close = () => {
    overlay.remove();
    document.removeEventListener('keydown', onKeyDown);
    previousFocus?.focus();
  };

  const onKeyDown = (event: KeyboardEvent) => {
    if (event.key === 'Escape') {
      event.preventDefault();
      close();
    }
  };

  overlay.addEventListener('click', close);
  document.addEventListener('keydown', onKeyDown);
  document.body.appendChild(overlay);
  overlay.focus();
}

export function renderAssistantImageBlock(
  block: { kind: 'image'; pending: boolean; failed?: boolean; image?: { relative_path: string } },
  target: MediaTarget,
): TemplateResult | typeof nothing {
  if (block.pending) {
    return html`
      <div class="image-placeholder">
        <div class="image-placeholder-label">Generating image…</div>
      </div>
    `;
  }
  if (block.failed) {
    return html`
      <div class="image-placeholder">
        <div class="image-placeholder-label">Image generation failed</div>
      </div>
    `;
  }
  if (!block.image) {
    return nothing;
  }
  const imgSrc = mediaUrl(target, block.image.relative_path);
  return html`
    <img src=${imgSrc} loading="lazy" class="message-inline-image generated-image"
         @click=${() => openLightbox(imgSrc)}
         @error=${(e: Event) => {(e.target as HTMLImageElement).src = BROKEN_IMAGE_SVG; (e.target as HTMLImageElement).classList.add('broken-image')}}
         alt="AI generated image">
  `;
}

export function renderMediaAttachment(
  media: { relative_path: string; media_type: string },
  target: MediaTarget,
): TemplateResult | typeof nothing {
  if (media.media_type.startsWith('image/')) {
    return html`
      <img src=${mediaUrl(target, media.relative_path)}
           loading="lazy" class="message-inline-image"
           @click=${(e: Event) => openLightbox((e.target as HTMLImageElement).src)}
           @error=${(e: Event) => {(e.target as HTMLImageElement).src = BROKEN_IMAGE_SVG; (e.target as HTMLImageElement).classList.add('broken-image')}}
           alt="Media">
    `;
  }
  if (media.media_type === 'application/pdf') {
    return html`
      <a href=${mediaUrl(target, media.relative_path)}
         target="_blank" rel="noopener noreferrer"
         class="message-media-link">
         📄 View PDF
      </a>
    `;
  }
  return nothing;
}

function mediaTypeFromFilename(filename: string): string {
  const lower = filename.toLowerCase();
  if (lower.endsWith('.pdf')) return 'application/pdf';
  if (lower.endsWith('.png')) return 'image/png';
  if (lower.endsWith('.jpg') || lower.endsWith('.jpeg')) return 'image/jpeg';
  if (lower.endsWith('.gif')) return 'image/gif';
  if (lower.endsWith('.webp')) return 'image/webp';
  return 'application/octet-stream';
}

function renderUser(item: UserTimelineItem, context: TimelineRenderContext): TemplateResult {
  return html`
    <article class="chat-bubble chat-bubble-user timeline-user">
      <div class="message-meta">You · ${formatTimestamp(item.createdAt)}</div>
      ${item.content ? html`<pre class="timeline-pre message-bubble-content">${item.content}</pre>` : nothing}
      ${item.media && item.media.length > 0 ? html`
        <div class="message-media-row">
          ${item.media.map(m => renderMediaAttachment(m, { sessionId: context.sessionId, subagentId: context.currentSubagentId }))}
        </div>
      ` : nothing}
    </article>
  `;
}

function formatLocalDateTime(epochSeconds: number): string {
  const date = new Date(epochSeconds * 1000);
  const pad = (value: number): string => String(value).padStart(2, '0');
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

function formatWaitDuration(seconds: number): string {
  const total = Math.max(0, Math.floor(seconds));
  if (total >= 86400) {
    return `${Math.floor(total / 86400)}d ${Math.floor((total % 86400) / 3600)}h`;
  }
  if (total >= 3600) {
    return `${Math.floor(total / 3600)}h ${Math.floor((total % 3600) / 60)}m`;
  }
  if (total >= 60) {
    return `${Math.floor(total / 60)}m`;
  }
  return `${total}s`;
}

export function renderRateLimitAlert(rateLimit: NonNullable<AssistantTimelineItem['rateLimit']>): TemplateResult {
  return html`<div class="inline-alert warning multiline">Rate limited; retrying at ${formatLocalDateTime(rateLimit.resetAtEpochSecs)} (~${formatWaitDuration(rateLimit.waitSecs)}) -- ${rateLimit.reason}</div>`;
}

function renderAssistant(item: AssistantTimelineItem, context: TimelineRenderContext): TemplateResult {
  return html`
    <article class="chat-bubble chat-bubble-assistant timeline-assistant">
      <div class="message-meta">
        <span>Assistant</span>
        <span>${formatTimestamp(item.createdAt)}</span>
      </div>
      ${item.thinking
        ? html`
            <details class="thinking-panel">
              <summary>Reasoning stream</summary>
              <pre class="timeline-pre">${item.thinking}</pre>
            </details>
          `
        : nothing}
      ${item.rateLimit ? renderRateLimitAlert(item.rateLimit) : nothing}
      ${item.retry && item.contentBlocks.length === 0
        ? html`<div class="inline-alert warning multiline">Retrying... (attempt ${item.retry.attempt}/${item.retry.maxRetries}) -- ${item.retry.reason}</div>`
        : nothing}
      ${item.contentBlocks.map((block) => {
        if (block.kind === 'text') {
          return block.text
            ? html`<div class="message-bubble-content markdown-content">${unsafeHTML(renderMarkdownToHtml(block.text))}</div>`
            : nothing;
        }
        if (block.kind === 'image') {
          return renderAssistantImageBlock(block, { sessionId: context.sessionId, subagentId: context.currentSubagentId });
        }
      })}
      ${item.error ? html`<div class="inline-alert error">${item.error}</div>` : nothing}
      ${(item.inputTokens ?? item.outputTokens ?? item.reasoningTokens ?? item.cacheCreationTokens ?? item.cacheReadTokens) !== null
        ? html`
            <footer class="timeline-footer">
              ${formatTokenFooter(item.inputTokens, item.outputTokens, item.cacheCreationTokens, item.cacheReadTokens, item.reasoningTokens)}
            </footer>
          `
        : nothing}
    </article>
  `;
}

function renderTool(item: ToolTimelineItem, context: TimelineRenderContext): TemplateResult {
  const canToggle = Boolean(context.timelineStore || context.toggleTimelineItemExpansion);
  const expanded = canToggle ? (context.timelineStore?.isExpanded(item.id) ?? false) : true;
  const toggle = () => {
    if (context.toggleTimelineItemExpansion) {
      context.toggleTimelineItemExpansion(item.id);
    } else {
      context.timelineStore?.toggleExpanded(item.id);
    }
  };

  if (canToggle && !expanded) {
    return renderCollapsedExpandableRow({
      kind: 'tool',
      cardClass: 'chat-card-tool timeline-tool',
      title: toolRowTitle(item),
      status: rowStatusIndicator('tool', item.endStatus, item.permissionState),
      toggle: {
        ariaLabel: `Expand tool ${item.toolName || 'Tool call'}`,
        onClick: toggle,
        onKeydown: (event: KeyboardEvent) => toggleExpandedOnKeydown(event, toggle),
      },
    });
  }

  return renderExpandedExpandableRow({
    kind: 'tool',
    cardClass: 'chat-card-tool timeline-tool',
    title: toolRowTitle(item),
    status: rowStatusIndicator('tool', item.endStatus, item.permissionState),
    toggle: canToggle
      ? {
          ariaLabel: `Collapse tool ${item.toolName || 'Tool call'}`,
          onClick: toggle,
          onKeydown: (event: KeyboardEvent) => toggleExpandedOnKeydown(event, toggle),
        }
      : undefined,
    action: renderExpandedRowAction('Open detail', hrefForRoute(toolDetailRoute(context.sessionId, item.toolCallId, context.currentSubagentId))),
    body: renderExpandedToolBody(item, { sessionId: context.sessionId, subagentId: context.currentSubagentId }),
    footer: renderToolFooterContent(item),
  });
}

function renderSubagent(item: SubagentTimelineItem, context: TimelineRenderContext): TemplateResult {
  const canToggle = Boolean(
    context.timelineStore || context.toggleTimelineItemExpansion || context.expandedSubagentIds || context.toggleSubagentExpansion,
  );
  const expanded = context.timelineStore?.isExpanded(item.id) ?? context.expandedSubagentIds?.has(item.conversationId) ?? !canToggle;
  const toggle = () => {
    if (context.toggleTimelineItemExpansion) {
      context.toggleTimelineItemExpansion(item.id);
    } else if (context.timelineStore) {
      context.timelineStore.toggleExpanded(item.id);
    } else {
      context.toggleSubagentExpansion?.(item.conversationId);
    }
  };

  const title = subagentRowTitle(item);
  if (canToggle && !expanded) {
    return renderCollapsedExpandableRow({
      kind: 'subagent',
      cardClass: 'chat-card-subagent timeline-subagent',
      title,
      status: rowStatusIndicator('subagent', item.endStatus, item.permissionState, item.pending === true),
      toggle: {
        ariaLabel: `Expand subagent ${title}`,
        onClick: toggle,
        onKeydown: (event: KeyboardEvent) => toggleExpandedOnKeydown(event, toggle),
      },
    });
  }

  return renderExpandedExpandableRow({
    kind: 'subagent',
    cardClass: 'chat-card-subagent timeline-subagent',
    title,
    status: rowStatusIndicator('subagent', item.endStatus, item.permissionState, item.pending === true),
    toggle: canToggle
      ? {
          ariaLabel: `Collapse subagent ${title}`,
          onClick: toggle,
          onKeydown: (event: KeyboardEvent) => toggleExpandedOnKeydown(event, toggle),
        }
      : undefined,
    action: item.pending
      ? nothing
      : renderExpandedRowAction('Open conversation', hrefForRoute(subagentDetailRoute(context.sessionId, item.conversationId))),
    body: renderExpandedSubagentBody(item),
    footer: renderSubagentFooterContent(item),
  });
}

function renderSystem(item: SystemTimelineItem): TemplateResult {
  return html`
    <article class="timeline-card chat-card compact-card chat-card-system timeline-system">
      <header class="chat-card-header">
        <div class="chat-card-title">System</div>
        <div class="chat-card-actions">
          ${statusBadge(item.level, item.level)}
          <span class="timeline-meta">${formatTimestamp(item.createdAt)}</span>
        </div>
      </header>
      <pre class="timeline-pre">${item.message}</pre>
    </article>
  `;
}

function renderSignal(item: SignalTimelineItem): TemplateResult {
  return html`
    <article class="timeline-card chat-card compact-card chat-card-signal timeline-signal">
      <header class="chat-card-header">
        <div class="chat-card-title">Event</div>
      </header>
      <div class="timeline-text">${item.label}</div>
      ${item.details ? html`<pre class="timeline-pre">${item.details}</pre>` : nothing}
    </article>
  `;
}

function renderRaw(item: RawTimelineItem): TemplateResult {
  return html`
    <article class="timeline-card chat-card compact-card chat-card-raw timeline-raw">
      <header class="chat-card-header">
        <div class="chat-card-title">${item.label}</div>
      </header>
      <pre class="timeline-pre">${prettyJson(item.rawJson)}</pre>
    </article>
  `;
}

export function renderTimelineItem(item: TimelineItem, context: TimelineRenderContext): TemplateResult {
  switch (item.kind) {
    case 'user':
      return renderUser(item, context);
    case 'assistant':
      return renderAssistant(item, context);
    case 'tool':
      return renderTool(item, context);
    case 'subagent':
      return renderSubagent(item, context);
    case 'system':
      return renderSystem(item);
    case 'signal':
      return renderSignal(item);
    case 'raw':
      return renderRaw(item);
  }
}

export function rawVariant(event: RawStreamEvent): string | null {
  return event.wire?.variant ?? null;
}
