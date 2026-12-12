import { useCallback, useEffect, useState } from "react";

import { Button } from "@/components/ui/button";
import { getSettings, listRuntimes, saveSettings } from "@/lib/api";
import type { RuntimeInfo, SettingsInfo } from "@/lib/types";

/** The word of a source, in Chinese and with the raw value in brackets. */
const SOURCE_LABEL: Record<string, string> = {
  system: "系统 (system)",
  managed: "托管 (managed)",
  custom: "自定义 (custom)",
};

/** The word of a runtime kind, in Chinese and with the raw value in brackets. */
const KIND_LABEL: Record<string, string> = {
  chrome: "Chrome (chrome)",
  chromeBeta: "Chrome Beta (chromeBeta)",
  chromium: "Chromium (chromium)",
  edge: "Edge (edge)",
  chromeForTesting: "Chrome for Testing (chromeForTesting)",
};

/**
 * The text of an error.
 *
 * A Tauri command hands its error back as a string, but a rejected promise
 * may also carry an `Error` or an object with a `message`.
 */
export function toMessage(error: unknown): string {
  if (typeof error === "string") return error;
  if (error instanceof Error) return error.message;
  if (error && typeof error === "object" && "message" in error) {
    const message = (error as { message?: unknown }).message;
    if (typeof message === "string") return message;
  }
  return String(error);
}

/**
 * Whether an identifier is the default runtime.
 *
 * The core writes the default runtime in upper case
 * (`defaultRuntimeID`, `json_format::uuid_option_uppercase`) while the
 * discovery writes the identifier of a runtime in lower case, so the two are
 * compared without the case.
 */
function isDefaultRuntime(settings: SettingsInfo | null, runtime: RuntimeInfo): boolean {
  if (!settings || !settings.defaultRuntimeID) return false;
  return settings.defaultRuntimeID.toLowerCase() === runtime.id.toLowerCase();
}

export default function RuntimesPage() {
  const [runtimes, setRuntimes] = useState<RuntimeInfo[]>([]);
  const [settings, setSettings] = useState<SettingsInfo | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [savingID, setSavingID] = useState<string | null>(null);

  const load = useCallback(async () => {
    setLoading(true);
    try {
      const [list, current] = await Promise.all([listRuntimes(), getSettings()]);
      setRuntimes(list);
      setSettings(current);
      setError(null);
    } catch (caught) {
      setError(toMessage(caught));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  // The success hint disappears on its own.
  useEffect(() => {
    if (!notice) return;
    const timer = window.setTimeout(() => setNotice(null), 3000);
    return () => window.clearTimeout(timer);
  }, [notice]);

  const handleSetDefault = async (runtime: RuntimeInfo) => {
    if (!settings) return;
    setSavingID(runtime.id);
    setError(null);
    try {
      // The settings are read first, so no field of the file is lost.
      await saveSettings({ ...settings, defaultRuntimeID: runtime.id });
      const fresh = await getSettings();
      setSettings(fresh);
      setNotice(`已将「${runtime.name}」设为默认运行时`);
    } catch (caught) {
      setError(toMessage(caught));
    } finally {
      setSavingID(null);
    }
  };

  return (
    <section className="flex flex-col gap-6">
      <header className="flex flex-col gap-1">
        <h1 className="text-2xl font-semibold tracking-tight">运行时</h1>
        <p className="text-sm text-muted-foreground">
          查看本机可用的浏览器运行时，并选择默认使用的运行时。
        </p>
      </header>

      {error ? <div className="text-sm text-destructive">{error}</div> : null}
      {notice ? <div className="text-sm text-muted-foreground">{notice}</div> : null}

      {loading ? (
        <div className="text-sm text-muted-foreground">加载中…</div>
      ) : runtimes.length === 0 ? (
        <div className="text-sm text-muted-foreground">暂无运行时</div>
      ) : (
        <ul className="flex flex-col gap-2">
          {runtimes.map((runtime) => {
            const isDefault = isDefaultRuntime(settings, runtime);
            return (
              <li key={runtime.id}>
                <article className="flex flex-col gap-3 rounded-lg border border-border bg-card p-4">
                  <div className="flex flex-wrap items-center gap-3">
                    <h2 className="text-base font-medium">{runtime.name}</h2>
                    <span className="text-sm text-muted-foreground">{runtime.version}</span>
                    {isDefault ? (
                      <span className="rounded-full border border-border px-2 py-0.5 text-xs text-foreground">
                        默认
                      </span>
                    ) : null}
                  </div>

                  <dl className="grid grid-cols-1 gap-x-6 gap-y-1 text-sm sm:grid-cols-2">
                    <div className="flex gap-2">
                      <dt className="text-muted-foreground">来源</dt>
                      <dd>{SOURCE_LABEL[runtime.source] ?? runtime.source}</dd>
                    </div>
                    <div className="flex gap-2">
                      <dt className="text-muted-foreground">内核</dt>
                      <dd>{KIND_LABEL[runtime.kind] ?? runtime.kind}</dd>
                    </div>
                    <div className="flex gap-2">
                      <dt className="text-muted-foreground">架构</dt>
                      <dd>{runtime.architecture}</dd>
                    </div>
                    <div className="flex gap-2">
                      <dt className="text-muted-foreground">标识</dt>
                      <dd className="truncate font-mono text-xs" title={runtime.id}>
                        {runtime.id}
                      </dd>
                    </div>
                  </dl>

                  <div className="flex flex-col gap-1">
                    <span className="text-sm text-muted-foreground">可执行文件</span>
                    <span className="font-mono text-xs break-all text-foreground">
                      {runtime.executablePath}
                    </span>
                  </div>

                  <div className="flex justify-end">
                    <Button
                      variant={isDefault ? "outline" : "default"}
                      size="sm"
                      disabled={isDefault || savingID === runtime.id}
                      onClick={() => handleSetDefault(runtime)}
                    >
                      {savingID === runtime.id ? "保存中…" : isDefault ? "已是默认" : "设为默认"}
                    </Button>
                  </div>
                </article>
              </li>
            );
          })}
        </ul>
      )}

      <p className="text-xs text-muted-foreground">托管运行时安装将在后续版本提供。</p>
    </section>
  );
}
