// Chat completion pure helpers: system-message construction,
// chat export formats, and JSON completion content extraction.
// Verbatim moves from api.ts (S-51); behaviour-identical.

import type { ChatMessageRecord, ChatRecord, PromptRecord } from "../api";
import { isRecord } from "./sse";

/// Markdown export of a chat: a `# title` heading, a metadata
/// list, then one `## <role>` section per message, separated by
/// blank lines and terminated by a trailing newline.
export function exportChatMarkdown(chat: ChatRecord, messages: ChatMessageRecord[]): string {
  const header = [
    `# ${chat.title}`,
    "",
    `- Chat: ${chat.id}`,
    `- Route: ${chat.route_alias ?? "—"}`,
    `- Recipe: ${chat.recipe_id ?? "—"}`,
    `- Created: ${chat.created_at}`,
    `- Updated: ${chat.updated_at}`,
  ].join("\n");
  const body = messages.map((message) => `## ${message.role}\n\n${message.content}`).join("\n\n");
  return body.length > 0 ? `${header}\n\n${body}\n` : `${header}\n`;
}

/// JSON export of a chat: `{chat, messages}` pretty-printed.
export function exportChatJson(chat: ChatRecord, messages: ChatMessageRecord[]): string {
  return JSON.stringify({ chat, messages }, null, 2);
}

export interface CompletionMessage {
  role: string;
  content: string;
}

/// Builds the `system` message applied to a chat run from a
/// Prompt Library entry: its `system_prompt` when set, else its
/// body; `null` when neither carries text.
export function buildSystemMessage(
  prompt: PromptRecord | null | undefined,
): CompletionMessage | null {
  if (prompt === null || prompt === undefined) {
    return null;
  }
  const fromSystem = prompt.system_prompt;
  const content =
    fromSystem !== undefined && fromSystem !== null && fromSystem.trim().length > 0
      ? fromSystem
      : prompt.body;
  if (content.trim().length === 0) {
    return null;
  }
  return { role: "system", content };
}

export function completionContentFromJson(value: unknown): string {
  if (!isRecord(value) || !Array.isArray(value.choices)) {
    return "";
  }
  const first: unknown = value.choices[0];
  if (!isRecord(first) || !isRecord(first.message)) {
    return "";
  }
  return typeof first.message.content === "string" ? first.message.content : "";
}
