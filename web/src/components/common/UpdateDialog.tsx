// Update dialog: current version, check / download / install pipeline and the standalone update settings
// (auto-check toggle + interval). Opening the dialog refreshes the snapshot; the watcher keeps polling while
// it stays open so progress moves smoothly.
import { useEffect, type ReactNode } from "react";
import {
  ArrowUpCircle,
  CheckCircle2,
  Loader2,
  RefreshCw,
  TriangleAlert,
} from "lucide-react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Label } from "@/components/ui/label";
import { Progress } from "@/components/ui/progress";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { Markdown } from "@/components/ai/Markdown";
import { UPDATE_INTERVAL_OPTIONS } from "@/data/updateTypes";
import { isTauri } from "@/lib/bridge";
import { useT } from "@/lib/i18n";
import { cn } from "@/lib/utils";
import { useAppStore } from "@/store/useStore";

function formatBytes(n: number): string {
  if (!Number.isFinite(n) || n <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB"];
  let value = n;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value.toFixed(unit === 0 || value >= 10 ? 0 : 1)} ${units[unit]}`;
}

function formatTime(ms: number): string {
  try {
    return new Date(ms).toLocaleString();
  } catch {
    return "";
  }
}

function messageOf(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

export function UpdateDialog() {
  const { t, format } = useT();
  const open = useAppStore((s) => s.updateDialogOpen);
  const setOpen = useAppStore((s) => s.setUpdateDialogOpen);
  const status = useAppStore((s) => s.updateStatus);
  const settings = useAppStore((s) => s.updateSettings);
  const load = useAppStore((s) => s.updateLoad);
  const saveSettings = useAppStore((s) => s.updateSaveSettings);
  const checkNow = useAppStore((s) => s.updateCheckNow);
  const startDownload = useAppStore((s) => s.updateStartDownload);
  const installNow = useAppStore((s) => s.updateInstallNow);
  const reveal = useAppStore((s) => s.updateReveal);

  const desktop = isTauri();
  const phase = status?.phase ?? "idle";
  const release = status?.release;
  const progress = status?.progress;
  const lastCheckedAt = settings?.lastCheckedAt ?? status?.lastCheckedAt;
  const busy =
    phase === "checking" || phase === "downloading" || phase === "installing";

  // Refresh on open. When nothing has been checked yet (and auto-check is on) start a check right away.
  useEffect(() => {
    if (!open || !desktop) return;
    void load().then(() => {
      const state = useAppStore.getState();
      if (
        state.updateStatus?.phase === "idle" &&
        state.updateSettings?.autoCheck
      ) {
        void state.updateCheckNow();
      }
    });
  }, [open, desktop, load]);

  const onAutoCheck = async (next: boolean) => {
    try {
      await saveSettings({ autoCheck: next });
    } catch (e) {
      toast.error(messageOf(e));
    }
  };
  const onInterval = async (value: string) => {
    try {
      await saveSettings({ checkIntervalMinutes: Number(value) });
    } catch (e) {
      toast.error(messageOf(e));
    }
  };
  const onReveal = async () => {
    try {
      await reveal();
    } catch (e) {
      toast.error(messageOf(e));
    }
  };

  const intervalLabel = (minutes: number) =>
    minutes % 60 === 0
      ? format("update.interval.hours", minutes / 60)
      : format("update.interval.minutes", minutes);
  const currentInterval = settings?.checkIntervalMinutes ?? 360;
  const intervalOptions = (
    UPDATE_INTERVAL_OPTIONS as readonly number[]
  ).includes(currentInterval)
    ? (UPDATE_INTERVAL_OPTIONS as readonly number[])
    : [currentInterval, ...UPDATE_INTERVAL_OPTIONS];
  const checkLabel =
    phase === "upToDate" || phase === "available" || phase === "error"
      ? t("update.recheck")
      : t("update.checkNow");

  let body: ReactNode;
  if (!desktop) {
    body = (
      <p className="text-sm text-muted-foreground">{t("update.desktopOnly")}</p>
    );
  } else if (phase === "checking") {
    body = (
      <div className="flex items-center gap-2 text-sm text-muted-foreground">
        <Loader2 className="h-4 w-4 animate-spin" />
        {t("update.checking")}
      </div>
    );
  } else if (phase === "available" && release) {
    body = (
      <div className="space-y-3">
        <div className="flex items-center gap-2 text-sm font-medium">
          <ArrowUpCircle className="h-4 w-4 text-primary" />
          {format("update.availableTitle", release.version)}
        </div>
        {release.notes.trim() ? (
          <div className="max-h-52 overflow-y-auto rounded-md border border-border bg-muted/30 p-3">
            <Markdown
              text={release.notes}
              className="text-xs leading-relaxed"
            />
          </div>
        ) : (
          <p className="text-xs text-muted-foreground">
            {t("update.notesUnavailable")}
          </p>
        )}
        <div className="flex items-center justify-between gap-2 text-xs text-muted-foreground">
          <span className="truncate font-mono">{release.assetName}</span>
          {release.assetSize > 0 && (
            <span className="shrink-0">{formatBytes(release.assetSize)}</span>
          )}
        </div>
        <Button size="sm" onClick={() => void startDownload()}>
          {t("update.download")}
        </Button>
      </div>
    );
  } else if (phase === "downloading") {
    body = (
      <div className="space-y-2">
        <div className="flex items-center gap-2 text-sm">
          <Loader2 className="h-4 w-4 animate-spin text-primary" />
          {format("update.downloading", release?.version ?? "")}
        </div>
        <Progress value={progress?.percent ?? 0} />
        <div className="flex items-center justify-between text-xs text-muted-foreground">
          <span>
            {progress
              ? `${formatBytes(progress.downloaded)} / ${
                  progress.total > 0 ? formatBytes(progress.total) : "…"
                }`
              : ""}
          </span>
          <span>{progress ? `${progress.percent}%` : ""}</span>
        </div>
        <p className="text-xs text-muted-foreground">
          {t("update.downloadBackgroundHint")}
        </p>
      </div>
    );
  } else if (phase === "downloaded") {
    body = (
      <div className="space-y-3">
        <div className="flex items-center gap-2 text-sm font-medium">
          <CheckCircle2 className="h-4 w-4 text-success" />
          {format("update.downloadedTitle", release?.version ?? "")}
        </div>
        <p className="text-xs text-muted-foreground">
          {t("update.downloadedHint")}
        </p>
        <Button size="sm" onClick={() => void installNow()}>
          <RefreshCw className="h-3.5 w-3.5" />
          {t("update.installNow")}
        </Button>
      </div>
    );
  } else if (phase === "installing") {
    body = (
      <div className="flex items-center gap-2 text-sm">
        <Loader2 className="h-4 w-4 animate-spin text-primary" />
        {t("update.installing")}
      </div>
    );
  } else if (phase === "error") {
    body = (
      <div className="space-y-3">
        <div className="flex items-start gap-2 text-sm text-destructive">
          <TriangleAlert className="mt-0.5 h-4 w-4 shrink-0" />
          <span className="break-words">
            {status?.error ?? t("update.failed")}
          </span>
        </div>
        <div className="flex items-center gap-2">
          {status?.downloadedPath ? (
            <Button size="sm" onClick={() => void installNow()}>
              <RefreshCw className="h-3.5 w-3.5" />
              {t("update.retryInstall")}
            </Button>
          ) : (
            <Button size="sm" variant="outline" onClick={() => void checkNow()}>
              <RefreshCw className="h-3.5 w-3.5" />
              {t("update.retry")}
            </Button>
          )}
          {status?.downloadedPath && (
            <Button size="sm" variant="ghost" onClick={() => void onReveal()}>
              {t("update.reveal")}
            </Button>
          )}
        </div>
      </div>
    );
  } else if (phase === "upToDate") {
    body = (
      <div className="flex items-center gap-2 text-sm">
        <CheckCircle2 className="h-4 w-4 text-success" />
        {t("update.upToDate")}
      </div>
    );
  } else {
    body = (
      <p className="text-sm text-muted-foreground">{t("update.idleHint")}</p>
    );
  }

  return (
    <Dialog open={open} onOpenChange={setOpen}>
      <DialogContent className="sm:max-w-lg">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <RefreshCw className="h-4 w-4" />
            {t("update.title")}
          </DialogTitle>
          <DialogDescription>
            {t("update.description")}
            {status?.currentVersion
              ? ` · ${format("update.currentVersion", status.currentVersion)}`
              : ""}
          </DialogDescription>
        </DialogHeader>

        <div className="space-y-4">
          {body}

          {desktop && settings && (
            <div className="space-y-3 rounded-md border border-border bg-muted/20 p-3">
              <div className="flex items-center justify-between gap-4">
                <div className="space-y-0.5">
                  <Label htmlFor="update-auto-check" className="font-medium">
                    {t("update.settings.autoCheck")}
                  </Label>
                  <p className="text-xs text-muted-foreground">
                    {t("update.settings.autoCheckHint")}
                  </p>
                </div>
                <Switch
                  id="update-auto-check"
                  checked={settings.autoCheck}
                  onCheckedChange={(v) => void onAutoCheck(v)}
                />
              </div>
              <div className="flex items-center justify-between gap-4">
                <Label
                  htmlFor="update-interval"
                  className={cn(!settings.autoCheck && "text-muted-foreground")}
                >
                  {t("update.settings.interval")}
                </Label>
                <Select
                  value={String(currentInterval)}
                  disabled={!settings.autoCheck}
                  onValueChange={(v) => void onInterval(v)}
                >
                  <SelectTrigger id="update-interval" className="w-32">
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    {intervalOptions.map((minutes) => (
                      <SelectItem key={minutes} value={String(minutes)}>
                        {intervalLabel(minutes)}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </div>
              {lastCheckedAt ? (
                <p className="text-xs text-muted-foreground">
                  {format(
                    "update.settings.lastChecked",
                    formatTime(lastCheckedAt),
                  )}
                </p>
              ) : null}
            </div>
          )}
        </div>

        <DialogFooter className="flex-row items-center justify-between gap-2 sm:justify-between">
          <Button
            size="sm"
            variant="outline"
            disabled={busy || !desktop}
            onClick={() => void checkNow()}
          >
            {phase === "checking" ? (
              <Loader2 className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <RefreshCw className="h-3.5 w-3.5" />
            )}
            {checkLabel}
          </Button>
          <Button size="sm" variant="ghost" onClick={() => setOpen(false)}>
            {t("common.close")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
