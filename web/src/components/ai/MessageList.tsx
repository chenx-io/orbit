// AI message stream: history (user bubbles / assistant text / tool results) plus the current turn's streaming text,
// tool cards, change cards and long-task progress.
//
// Assistant prose is Markdown-rendered; user input and tool results stay plain text (the former is the user's own words and
// the latter is high-fidelity content such as JSON, where Markdown would just swallow symbols like `*` and `_`).
import { type ReactNode, useEffect, useRef, useState } from "react";
import {
  ArrowDown,
  Check,
  Copy,
  Loader2,
  Pencil,
  RotateCcw,
  Wrench,
} from "lucide-react";
import type {
  AiMessage,
  AiProposal,
  AiSession,
  AiToolCard as AiToolCardData,
} from "@/data/aiTypes";
import { useT } from "@/lib/i18n";
import { toolLabelKey, toolSubject } from "@/lib/ai/proposal";
import { ToolCallCard } from "./ToolCallCard";
import { ProposalCard } from "./ProposalCard";
import { Markdown } from "./Markdown";

/** How many pixels from the bottom still counts as "at the bottom" (below it the view auto-follows). */
const NEAR_BOTTOM_PX = 48;

/** Small icon action revealed on hover of a message row (copy / edit / regenerate). */
function IconAction({
  title,
  onClick,
  children,
}: {
  title: string;
  onClick: () => void;
  children: ReactNode;
}) {
  return (
    <button
      type="button"
      title={title}
      aria-label={title}
      onClick={onClick}
      className="cursor-pointer rounded p-0.5 text-muted-foreground opacity-0 transition-opacity group-hover:opacity-100 hover:text-foreground focus-visible:opacity-100"
    >
      {children}
    </button>
  );
}

/** Copy the whole plain-text body of one message (code blocks already have their own copy button). */
function CopyButton({ text }: { text: string }) {
  const { t } = useT();
  const [copied, setCopied] = useState(false);
  return (
    <IconAction
      title={copied ? t("ai.message.copied") : t("ai.message.copy")}
      onClick={() => {
        void navigator.clipboard?.writeText(text).then(() => {
          setCopied(true);
          window.setTimeout(() => setCopied(false), 1200);
        });
      }}
    >
      {copied ? <Check className="h-3 w-3" /> : <Copy className="h-3 w-3" />}
    </IconAction>
  );
}

/** Index + text of the closest user message before `before` (the anchor of "regenerate"). */
function lastUserBefore(
  messages: AiMessage[],
  before: number,
): { index: number; text: string } | null {
  for (let j = before - 1; j >= 0; j -= 1) {
    if (messages[j].role === "user") {
      return { index: j, text: messages[j].text };
    }
  }
  return null;
}

function AssistantText({ text }: { text: string }) {
  // Assistant replies are rendered as Markdown (the model almost always emits code blocks/lists/tables)
  return <Markdown text={text} />;
}

/** Tool results in history: collapsed into one row (the same shape as "thinking"), expanding shows the result body. */
function HistoryToolRow({ message }: { message: AiMessage }) {
  const { t } = useT();
  const name = message.toolName ?? "tool";
  const ok = message.toolOk !== false;
  return (
    <details className="rounded-md bg-muted/30 px-2 py-1">
      <summary className="cursor-pointer text-xs text-muted-foreground">
        <Wrench className="mr-1 inline h-3 w-3 align-[-1px]" />
        {t(toolLabelKey(name), name)}
        {" · "}
        <span className={ok ? "text-success" : "text-destructive"}>
          {t(ok ? "ai.status.completed" : "ai.status.failed")}
        </span>
      </summary>
      {message.text && (
        <pre className="mt-1 max-h-40 overflow-auto whitespace-pre-wrap break-words font-mono text-xs text-muted-foreground">
          {message.text}
        </pre>
      )}
    </details>
  );
}

export interface MessageListProps {
  session: AiSession | null;
  streaming: boolean;
  streamText: string;
  streamReasoning: string;
  toolCards: AiToolCardData[];
  steps: string[];
  /** Changes persisted in this turn (the Agent mode write replay) */
  applied: AiProposal[];
  /** Ids of applied changes already reverted */
  reverted: string[];
  /** Revert a single applied change */
  onRevertProposal: (proposalId: string) => void;
  /** Revert every change applied in one turn */
  onRevertTurn: (turnId: string) => void;
  /** Authorization decisions on tool cards (only execution-type tools use them); `remember` = always allow this session */
  onDecide: (callId: string, allow: boolean, remember?: boolean) => void;
  /**
   * Drop the messages from `index` on and resend `text` (edit a user message / regenerate an answer).
   * The backend truncates the stored session to the same index before appending the new message.
   */
  onRewind: (index: number, text: string) => void;
}

export function MessageList({
  session,
  streaming,
  streamText,
  streamReasoning,
  toolCards,
  steps,
  applied,
  reverted,
  onRevertProposal,
  onRevertTurn,
  onDecide,
  onRewind,
}: MessageListProps) {
  const { t, format } = useT();
  const scrollerRef = useRef<HTMLDivElement>(null);
  const [follow, setFollow] = useState(true);
  /** Inline editor for a user message: index being edited + its draft text */
  const [editingIndex, setEditingIndex] = useState<number | null>(null);
  const [editText, setEditText] = useState("");

  // Drop a stale editor when switching sessions or once a turn starts
  useEffect(() => {
    setEditingIndex(null);
  }, [session?.id, streaming]);

  const submitEdit = (index: number) => {
    const next = editText.trim();
    if (!next || streaming) return;
    setEditingIndex(null);
    onRewind(index, next);
  };

  const messages = session?.messages ?? [];
  const lastMsg = messages[messages.length - 1];

  // Follow new content automatically while still at the bottom (without interrupting a user scrolling up through history)
  useEffect(() => {
    if (!follow) return;
    const el = scrollerRef.current;
    if (!el) return;
    el.scrollTop = el.scrollHeight;
  }, [
    follow,
    messages.length,
    streamText,
    toolCards.length,
    applied.length,
    lastMsg?.text,
  ]);

  const onScroll = () => {
    const el = scrollerRef.current;
    if (!el) return;
    const distance = el.scrollHeight - el.scrollTop - el.clientHeight;
    setFollow(distance <= NEAR_BOTTOM_PX);
  };

  return (
    <div className="relative min-h-0 flex-1">
      <div
        ref={scrollerRef}
        onScroll={onScroll}
        className="h-full space-y-2.5 overflow-y-auto px-3 py-3"
      >
        {messages.map((m, i) => {
          if (m.role === "system") return null;
          if (m.role === "user") {
            if (editingIndex === i) {
              return (
                <div key={i} className="flex flex-col gap-1">
                  <textarea
                    autoFocus
                    value={editText}
                    onChange={(e) => setEditText(e.target.value)}
                    rows={Math.min(6, Math.max(2, editText.split("\n").length))}
                    onKeyDown={(e) => {
                      if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) {
                        submitEdit(i);
                      }
                      if (e.key === "Escape") setEditingIndex(null);
                    }}
                    className="w-full resize-none rounded-md border border-input bg-transparent px-2 py-1.5 text-xs outline-none focus-visible:border-ring focus-visible:ring-[3px] focus-visible:ring-ring/50"
                  />
                  <div className="flex items-center gap-1">
                    <span className="mr-auto text-[11px] text-muted-foreground">
                      {t("ai.message.editHint")}
                    </span>
                    <button
                      type="button"
                      onClick={() => setEditingIndex(null)}
                      className="cursor-pointer rounded border border-border px-2 py-0.5 text-xs text-muted-foreground hover:text-foreground"
                    >
                      {t("common.cancel")}
                    </button>
                    <button
                      type="button"
                      disabled={!editText.trim() || streaming}
                      onClick={() => submitEdit(i)}
                      className="inline-flex cursor-pointer items-center gap-1 rounded bg-primary px-2 py-0.5 text-xs text-primary-foreground disabled:cursor-not-allowed disabled:opacity-50"
                    >
                      <Check className="h-3 w-3" />
                      {t("ai.message.resend")}
                    </button>
                  </div>
                </div>
              );
            }
            return (
              <div
                key={i}
                className="group flex items-center justify-end gap-1"
              >
                {!streaming && (
                  <>
                    <IconAction
                      title={t("ai.message.edit")}
                      onClick={() => {
                        setEditingIndex(i);
                        setEditText(m.text);
                      }}
                    >
                      <Pencil className="h-3 w-3" />
                    </IconAction>
                    <CopyButton text={m.text} />
                  </>
                )}
                <div className="max-w-[85%] whitespace-pre-wrap break-words rounded-md bg-primary px-2.5 py-1.5 text-xs text-primary-foreground">
                  {m.text}
                </div>
              </div>
            );
          }
          if (m.role === "tool") return <HistoryToolRow key={i} message={m} />;
          return (
            <div key={i} className="group space-y-1.5">
              {m.reasoning && (
                <details className="rounded-md border border-border bg-muted/30 px-2.5 py-1.5">
                  <summary className="cursor-pointer text-xs text-muted-foreground">
                    {t("ai.reasoning")}
                  </summary>
                  <pre className="mt-1 max-h-40 overflow-auto whitespace-pre-wrap break-words font-mono text-xs text-muted-foreground">
                    {m.reasoning}
                  </pre>
                </details>
              )}
              {m.text && <AssistantText text={m.text} />}
              {m.text && (
                <div className="flex items-center gap-1 pl-0.5">
                  <CopyButton text={m.text} />
                  {!streaming &&
                    (() => {
                      const prevUser = lastUserBefore(messages, i);
                      return prevUser ? (
                        <IconAction
                          title={t("ai.message.retry")}
                          onClick={() =>
                            onRewind(prevUser.index, prevUser.text)
                          }
                        >
                          <RotateCcw className="h-3 w-3" />
                        </IconAction>
                      ) : null;
                    })()}
                </div>
              )}
              {/* Tool calls in history: collapsed into one row (tool name · entity name), expanding on demand shows the argument JSON.
                  This used to be a **permanent JSON block** — create-request / load-test arguments are large and filled the conversation within a few turns,
                  while what users need in the conversation is "what was done", not the raw arguments. */}
              {m.toolCalls?.map((call) => {
                const subject = toolSubject(call.arguments);
                return (
                  <details
                    key={call.id}
                    className="rounded-md bg-muted/30 px-2 py-1"
                  >
                    <summary className="cursor-pointer text-xs text-muted-foreground">
                      <Wrench className="mr-1 inline h-3 w-3 align-[-1px]" />
                      {t(toolLabelKey(call.name), call.name)}
                      {subject && (
                        <span className="text-foreground/70"> · {subject}</span>
                      )}
                    </summary>
                    <pre className="mt-1 max-h-40 overflow-auto rounded bg-background/70 p-1.5 font-mono text-xs">
                      {JSON.stringify(call.arguments, null, 2)}
                    </pre>
                  </details>
                );
              })}
            </div>
          );
        })}

        {/* ── Current turn (the part not yet persisted) ── */}
        {streamReasoning && (
          <details
            open
            className="rounded-md border border-border bg-muted/30 px-2.5 py-1.5"
          >
            <summary className="cursor-pointer text-xs text-muted-foreground">
              {t("ai.reasoning")}
            </summary>
            <pre className="mt-1 max-h-40 overflow-auto whitespace-pre-wrap break-words font-mono text-xs text-muted-foreground">
              {streamReasoning}
            </pre>
          </details>
        )}

        {/* Prose before tool cards: within a turn the model always speaks first and then makes tool calls */}
        {streamText && <AssistantText text={streamText} />}

        {toolCards.map((card) => (
          <ToolCallCard
            key={card.callId}
            card={card}
            onDecide={
              card.status === "pendingApproval"
                ? (allow, remember) => onDecide(card.callId, allow, remember)
                : undefined
            }
          />
        ))}

        {/* "Revert this turn": only after the turn has settled (reverting mid-turn would race the still-running writes) */}
        {(() => {
          if (streaming) return null;
          const pending = applied.filter((p) => !reverted.includes(p.id));
          const turnId = pending[0]?.turnId;
          if (!turnId) return null;
          const count = pending.filter((p) => p.turnId === turnId).length;
          return (
            <div className="flex items-center justify-end">
              <button
                type="button"
                onClick={() => onRevertTurn(turnId)}
                className="cursor-pointer rounded border border-border px-2 py-0.5 text-xs text-muted-foreground transition-colors hover:border-destructive/50 hover:text-destructive"
              >
                {format("ai.proposal.revertTurn", count)}
              </button>
            </div>
          );
        })()}

        {applied.map((p) => (
          <ProposalCard
            key={p.id}
            proposal={p}
            reverted={reverted.includes(p.id)}
            onRevert={() => onRevertProposal(p.id)}
          />
        ))}

        {streaming && !streamText && (
          <div className="flex items-center gap-2 text-xs text-muted-foreground">
            <Loader2 className="h-3.5 w-3.5 animate-spin" />
            {t("ai.thinking")}
          </div>
        )}

        {steps.length > 0 && (
          <details className="rounded-md border border-border bg-muted/30 px-2.5 py-1.5">
            <summary className="cursor-pointer text-xs text-muted-foreground">
              {t("ai.steps")} ({steps.length})
            </summary>
            <ul className="mt-1 space-y-0.5">
              {steps.map((s, i) => (
                <li
                  key={i}
                  className="truncate font-mono text-xs text-muted-foreground"
                >
                  {s}
                </li>
              ))}
            </ul>
          </details>
        )}
      </div>

      {!follow && (
        <button
          type="button"
          onClick={() => {
            setFollow(true);
            const el = scrollerRef.current;
            if (el) el.scrollTop = el.scrollHeight;
          }}
          className="absolute bottom-3 left-1/2 flex -translate-x-1/2 items-center gap-1 rounded-full border border-border bg-popover px-2.5 py-1 text-xs text-muted-foreground shadow-md hover:text-foreground"
        >
          <ArrowDown className="h-3.5 w-3.5" />
          {t("ai.scrollToBottom")}
        </button>
      )}
    </div>
  );
}
