// Context usage indicator: shows "estimated tokens actually sent this round / budget".
//
// The numbers come from the same Rust code that trims history (`orbit_ai::session::context_usage`), so it is not just
// decoration: once the budget is exceeded (`trimmed`), older messages are dropped and the tooltip says so.
import { Gauge } from "lucide-react";
import type { AiContextUsage, AiUsage } from "@/data/aiTypes";
import { cn } from "@/lib/utils";
import { useT } from "@/lib/i18n";

/** Compact token display: 1234 → 1.2k (component files only export components, so this stays private). */
function formatTokens(value: number): string {
  if (value < 1000) return String(value);
  return `${(value / 1000).toFixed(1)}k`;
}

export interface ContextUsageProps {
  usage: AiContextUsage | null;
  /** Real usage reported by the model for the most recent turn (shown in the tooltip) */
  lastUsage: AiUsage | null;
}

export function ContextUsage({ usage, lastUsage }: ContextUsageProps) {
  const { t, format } = useT();
  if (!usage) {
    return (
      <span className="flex items-center gap-1 px-1.5 text-xs text-muted-foreground">
        <Gauge className="h-3.5 w-3.5" />—
      </span>
    );
  }
  const over = usage.ratio >= 0.9;
  const tooltip = [
    format(
      "ai.context.tooltip",
      usage.sentMessages,
      usage.totalMessages,
      formatTokens(usage.sentTokens),
      formatTokens(usage.budgetTokens),
    ),
    usage.trimmed ? t("ai.context.trimmed") : "",
    lastUsage
      ? format(
          "ai.context.lastTurn",
          formatTokens(lastUsage.inputTokens),
          formatTokens(lastUsage.outputTokens),
        )
      : "",
    lastUsage && (lastUsage.cacheReadTokens ?? 0) > 0
      ? format(
          "ai.context.cache",
          formatTokens(lastUsage.cacheReadTokens ?? 0),
          formatTokens(lastUsage.cacheWriteTokens ?? 0),
        )
      : "",
  ]
    .filter(Boolean)
    .join(" · ");

  return (
    <span
      title={tooltip}
      className={cn(
        "flex items-center gap-1 px-1.5 text-xs",
        over ? "text-warning" : "text-muted-foreground",
      )}
    >
      <Gauge className="h-3.5 w-3.5" />
      <span className="font-mono tabular-nums">
        ≈{formatTokens(usage.sentTokens)}/{formatTokens(usage.budgetTokens)}
      </span>
    </span>
  );
}
