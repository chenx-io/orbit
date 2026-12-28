import {
  AlertCircle,
  AlertTriangle,
  ArrowLeft,
  CheckCircle2,
  Download,
  Loader2,
} from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { DialogFooter } from "@/components/ui/dialog";
import { ScrollArea } from "@/components/ui/scroll-area";
import type { ExportPreviewIssue, ExportPreviewResult } from "@/lib/bridge";
import { useT } from "@/lib/i18n";
import { cn, methodBg } from "@/lib/utils";

interface ExportPreviewViewProps {
  preview: ExportPreviewResult;
  onBack: () => void;
  onExport: () => void;
  exporting?: boolean;
}

function issueText(
  issue: ExportPreviewIssue,
  t: (key: string, fallback?: string) => string,
  format: (key: string, ...args: (string | number)[]) => string,
): string {
  switch (issue.code) {
    case "unsupported_protocol":
      return format(
        "export.preview.issue.unsupportedProtocol",
        issue.detail || "?",
      );
    case "missing_request":
      return format("export.preview.issue.missingRequest", issue.detail || "");
    case "duplicate_operation":
      return format(
        "export.preview.issue.duplicateOperation",
        issue.detail || "",
      );
    case "path_with_query":
      return format("export.preview.issue.pathWithQuery", issue.detail || "");
    case "invalid_path":
      return format("export.preview.issue.invalidPath", issue.detail || "");
    case "non_standard_method":
      return format(
        "export.preview.issue.nonStandardMethod",
        issue.detail || "",
      );
    case "empty_url":
      return t("export.preview.issue.emptyUrl");
    default:
      return issue.detail ? `${issue.code}: ${issue.detail}` : issue.code;
  }
}

/** Export preview panel: lists every endpoint in scope and flags those with export problems. */
export function ExportPreviewView({
  preview,
  onBack,
  onExport,
  exporting = false,
}: ExportPreviewViewProps) {
  const { t, format } = useT();
  const allGood = preview.errorCount === 0 && preview.warningCount === 0;

  return (
    <div className="flex min-h-0 flex-col gap-3">
      <div className="flex flex-wrap items-center gap-2 text-xs">
        <Badge variant="outline">
          {format("export.preview.total", preview.total)}
        </Badge>
        <Badge variant="outline">
          {format("export.preview.exportable", preview.exportable)}
        </Badge>
        {preview.errorCount > 0 && (
          <Badge variant="destructive">
            {format("export.preview.errors", preview.errorCount)}
          </Badge>
        )}
        {preview.warningCount > 0 && (
          <Badge variant="warning">
            {format("export.preview.warnings", preview.warningCount)}
          </Badge>
        )}
        <span className="ml-auto font-mono text-muted-foreground">
          {preview.format}
        </span>
      </div>

      {allGood && (
        <div className="flex items-center gap-2 rounded-md border border-success/40 bg-success/10 px-3 py-2 text-xs text-success">
          <CheckCircle2 className="h-3.5 w-3.5 shrink-0" />
          {t("export.preview.allGood")}
        </div>
      )}

      <ScrollArea className="h-[40vh] rounded-md border border-border">
        <div className="space-y-1 p-2">
          {preview.endpoints.length === 0 ? (
            <div className="px-2 py-6 text-center text-xs text-muted-foreground">
              {t("export.empty")}
            </div>
          ) : (
            preview.endpoints.map((ep, i) => {
              const hasError = ep.issues.some(
                (issue) => issue.severity === "error",
              );
              const hasWarning = ep.issues.some(
                (issue) => issue.severity === "warning",
              );
              return (
                <div
                  key={`${ep.name}-${i}`}
                  className={cn(
                    "rounded-md border px-2 py-1.5 text-xs",
                    hasError
                      ? "border-destructive/40 bg-destructive/5"
                      : hasWarning
                        ? "border-warning/40 bg-warning/5"
                        : "border-transparent hover:bg-accent/10",
                  )}
                >
                  <div className="flex items-center gap-2">
                    {hasError ? (
                      <AlertCircle className="h-3.5 w-3.5 shrink-0 text-destructive" />
                    ) : hasWarning ? (
                      <AlertTriangle className="h-3.5 w-3.5 shrink-0 text-warning" />
                    ) : (
                      <CheckCircle2 className="h-3.5 w-3.5 shrink-0 text-success" />
                    )}
                    {ep.method ? (
                      <Badge
                        variant="outline"
                        className={cn(
                          "shrink-0 font-mono text-xs",
                          methodBg(ep.method),
                        )}
                      >
                        {ep.method}
                      </Badge>
                    ) : (
                      <Badge
                        variant="outline"
                        className="shrink-0 font-mono text-xs uppercase"
                      >
                        {ep.protocol}
                      </Badge>
                    )}
                    <span
                      className={cn(
                        "min-w-0 flex-1 truncate font-medium",
                        !ep.name && "italic text-muted-foreground",
                      )}
                    >
                      {ep.name || t("export.preview.unknownRequest")}
                    </span>
                    {!ep.included && (
                      <Badge variant="destructive" className="shrink-0">
                        {t("export.preview.excluded")}
                      </Badge>
                    )}
                    {ep.group && (
                      <span className="max-w-[30%] shrink-0 truncate font-mono text-xs text-muted-foreground">
                        {ep.group}
                      </span>
                    )}
                  </div>

                  {ep.url && (
                    <div
                      className="mt-1 truncate pl-5 font-mono text-xs text-muted-foreground"
                      title={ep.url}
                    >
                      {ep.url}
                    </div>
                  )}

                  {ep.issues.length > 0 && (
                    <ul className="mt-1.5 space-y-1 pl-5">
                      {ep.issues.map((issue, idx) => (
                        <li
                          key={idx}
                          className={cn(
                            "flex items-start gap-1.5",
                            issue.severity === "error"
                              ? "text-destructive"
                              : "text-warning",
                          )}
                        >
                          {issue.severity === "error" ? (
                            <AlertCircle className="mt-0.5 h-3 w-3 shrink-0" />
                          ) : (
                            <AlertTriangle className="mt-0.5 h-3 w-3 shrink-0" />
                          )}
                          <span className="min-w-0 break-words">
                            {issueText(issue, t, format)}
                          </span>
                        </li>
                      ))}
                    </ul>
                  )}
                </div>
              );
            })
          )}
        </div>
      </ScrollArea>

      <DialogFooter className="gap-2">
        <Button
          variant="outline"
          size="sm"
          onClick={onBack}
          disabled={exporting}
          className="gap-1.5"
        >
          <ArrowLeft className="h-3.5 w-3.5" />
          {t("export.preview.back")}
        </Button>
        <Button
          size="sm"
          onClick={onExport}
          disabled={exporting || preview.exportable === 0}
          className="gap-1.5"
        >
          {exporting ? (
            <Loader2 className="h-3.5 w-3.5 animate-spin" />
          ) : (
            <Download className="h-3.5 w-3.5" />
          )}
          {t("export.button")}
        </Button>
      </DialogFooter>
    </div>
  );
}
