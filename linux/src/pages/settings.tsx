import { useCallback, useEffect, useState, type ReactNode } from "react";

import { Button } from "@/components/ui/button";
import {
  autostartState,
  getSettings,
  recentDiagnostics,
  saveSettings,
  setAutostart as setAutostartEnabled,
} from "@/lib/api";
import type { AutostartState, DiagnosticEntry, SettingsInfo } from "@/lib/types";
import { toMessage } from "@/lib/utils";

/** The class of the text fields of the page. */
const INPUT_CLASS =
  "h-8 w-full rounded-lg border border-border bg-background px-2.5 text-sm outline-none focus-visible:border-ring focus-visible:ring-3 focus-visible:ring-ring/50 disabled:cursor-not-allowed disabled:opacity-60";

/** The class of the label of a field. */
const LABEL_CLASS = "text-sm font-medium";

/** The word of a level of the log, in Chinese and with the raw value in brackets. */
const LEVEL_LABEL: Record<string, string> = {
  info: "信息 (info)",
  warn: "警告 (warn)",
  error: "错误 (error)",
};

/** The editable part of the settings. */
interface SettingsForm {
  homeURL: string;
  debugPort: string;
  restrictWebRTC: boolean;
  disableNotifications: boolean;
  ignoreCertificateErrors: boolean;
  useTestType: boolean;
  colorizeBrowserInstances: boolean;
  autoConnectYakit: boolean;
  additionalFlags: string;
  defaultPluginIDs: string;
  mcpAutoStart: boolean;
}

/**
 * The editable part of a settings object.
 *
 * The port is kept as text and the plugin identifiers are kept as one line of
 * comma separated text, because both are edited as text.
 */
function toForm(settings: SettingsInfo): SettingsForm {
  return {
    homeURL: settings.homeURL,
    debugPort: String(settings.debugPort),
    restrictWebRTC: settings.restrictWebRTC,
    disableNotifications: settings.disableNotifications,
    ignoreCertificateErrors: settings.ignoreCertificateErrors,
    useTestType: settings.useTestType,
    colorizeBrowserInstances: settings.colorizeBrowserInstances,
    autoConnectYakit: settings.autoConnectYakit,
    additionalFlags: settings.additionalFlags,
    defaultPluginIDs: encodePluginIDs(settings.defaultPluginIDs),
    mcpAutoStart: settings.mcpAutoStart,
  };
}

/**
 * The identifiers of the plugins that are on by default.
 *
 * The text is split on the commas, every part is trimmed and the empty parts
 * are dropped.
 */
function decodePluginIDs(text: string): string[] {
  return text
    .split(",")
    .map((item) => item.trim())
    .filter((item) => item.length > 0);
}

/**
 * The text of the identifiers of the plugins that are on by default.
 */
function encodePluginIDs(ids: string[]): string {
  return ids.join(", ");
}

/**
 * Whether a text is a plugin identifier.
 *
 * The core stores the identifiers as UUIDs, and it drops every identifier it
 * cannot read, so a text that is not one is refused before the save instead
 * of vanishing without a word.
 */
function isPluginID(text: string): boolean {
  const value = text.trim().toLowerCase();
  if (/^[0-9a-f]{32}$/.test(value)) return true;
  return /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(value);
}

/**
 * The port of the form, when it is a usable one.
 *
 * A port is a whole number between 1 and 65535; the core stores a port in
 * 16 bits, so a port outside of that range would be thrown away silently.
 */
function parsePort(text: string): number | null {
  const trimmed = text.trim();
  if (!/^\d+$/.test(trimmed)) return null;
  const port = Number(trimmed);
  if (!Number.isInteger(port) || port < 1 || port > 65535) return null;
  return port;
}

/** Whether two identifiers are the same, whatever their case. */
function sameID(left: string, right: string): boolean {
  return left.trim().toLowerCase() === right.trim().toLowerCase();
}

interface FieldProps {
  id: string;
  label: string;
  hint?: string;
  error?: string | null;
  children: ReactNode;
}

/** One field of the form: its label, the field itself and its note. */
function Field({ id, label, hint, error, children }: FieldProps) {
  return (
    <div className="flex flex-col gap-1">
      <label className={LABEL_CLASS} htmlFor={id}>
        {label}
      </label>
      {children}
      {error ? (
        <p className="text-xs text-destructive">{error}</p>
      ) : hint ? (
        <p className="text-xs text-muted-foreground">{hint}</p>
      ) : null}
    </div>
  );
}

interface SwitchProps {
  id: string;
  checked: boolean;
  disabled?: boolean;
  onChange: () => void;
}

/** A switch: a button that is on or off. */
function Switch({ id, checked, disabled, onChange }: SwitchProps) {
  return (
    <button
      id={id}
      type="button"
      role="switch"
      aria-checked={checked}
      disabled={disabled}
      onClick={onChange}
      className={`relative h-5 w-9 shrink-0 rounded-full border border-border transition-colors ${
        checked ? "bg-primary" : "bg-muted"
      } disabled:cursor-not-allowed disabled:opacity-60`}
    >
      <span
        className={`absolute top-0.5 left-0.5 size-4 rounded-full bg-background transition-transform ${
          checked ? "translate-x-4" : "translate-x-0"
        }`}
        aria-hidden="true"
      />
    </button>
  );
}

interface SwitchRowProps {
  id: string;
  label: string;
  hint?: string;
  checked: boolean;
  disabled?: boolean;
  onChange: () => void;
}

/** One flag of the settings: its label and its switch. */
function SwitchRow({ id, label, hint, checked, disabled, onChange }: SwitchRowProps) {
  return (
    <div className="flex items-start justify-between gap-4">
      <div className="flex flex-col gap-1">
        <label className={LABEL_CLASS} htmlFor={id}>
          {label}
        </label>
        {hint ? <p className="text-xs text-muted-foreground">{hint}</p> : null}
      </div>
      <Switch id={id} checked={checked} disabled={disabled} onChange={onChange} />
    </div>
  );
}

export default function SettingsPage() {
  // The settings as they are read from the backend: they are the base of
  // every save, so no key of the file is lost.
  const [settings, setSettings] = useState<SettingsInfo | null>(null);
  // The form: what the user is editing.
  const [form, setForm] = useState<SettingsForm | null>(null);
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // The reason the settings could not be read: it is the reason of the
  // failure state of the page, and not the reason of a failed save.
  const [loadError, setLoadError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);

  // The autostart is not part of the settings file, so it has its own state.
  const [autostart, setAutostart] = useState<AutostartState | null>(null);
  const [autostartBusy, setAutostartBusy] = useState(false);
  const [autostartError, setAutostartError] = useState<string | null>(null);

  // The log of the application.
  const [diagnostics, setDiagnostics] = useState<DiagnosticEntry[]>([]);
  const [diagnosticsLoading, setDiagnosticsLoading] = useState(true);
  const [diagnosticsError, setDiagnosticsError] = useState<string | null>(null);

  const load = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const current = await getSettings();
      setSettings(current);
      setForm(toForm(current));
      setLoadError(null);
    } catch (caught) {
      // The settings could not be read: the page says it and offers a retry
      // instead of waiting for settings that will never come.
      setLoadError(toMessage(caught));
    } finally {
      setLoading(false);
    }
  }, []);

  const loadAutostart = useCallback(async () => {
    try {
      const state = await autostartState();
      setAutostart(state);
      setAutostartError(null);
    } catch (caught) {
      setAutostartError(toMessage(caught));
    }
  }, []);

  const loadDiagnostics = useCallback(async () => {
    setDiagnosticsLoading(true);
    try {
      const entries = await recentDiagnostics(20);
      setDiagnostics(entries);
      setDiagnosticsError(null);
    } catch (caught) {
      setDiagnosticsError(toMessage(caught));
    } finally {
      setDiagnosticsLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  useEffect(() => {
    void loadAutostart();
  }, [loadAutostart]);

  useEffect(() => {
    void loadDiagnostics();
  }, [loadDiagnostics]);

  // The success hint disappears on its own.
  useEffect(() => {
    if (!notice) return;
    const timer = window.setTimeout(() => setNotice(null), 3000);
    return () => window.clearTimeout(timer);
  }, [notice]);

  /** The port of the form, when it is a usable one. */
  const port = form ? parsePort(form.debugPort) : null;

  /** The error of the port field, when the port is not usable. */
  const portError = form && port === null ? "端口必须是 1 到 65535 之间的整数" : null;

  /** The identifiers of the plugins that are on by default. */
  const pluginIDs = form ? decodePluginIDs(form.defaultPluginIDs) : [];

  /** The identifiers that are not identifiers. */
  const badPluginIDs = pluginIDs.filter((id) => !isPluginID(id));

  /** The identifiers that are written twice, whatever their case. */
  const duplicatePluginIDs = pluginIDs.filter(
    (id, index) => pluginIDs.findIndex((other) => sameID(other, id)) !== index,
  );

  /** The error of the plugin field, when it cannot be written. */
  const pluginError =
    badPluginIDs.length > 0
      ? `以下不是合法的插件 ID（UUID）：${badPluginIDs.join("、")}`
      : duplicatePluginIDs.length > 0
        ? `以下插件 ID 重复了：${Array.from(new Set(duplicatePluginIDs)).join("、")}`
        : null;

  /** Write the form to the settings file. */
  const handleSave = async () => {
    if (!form) return;
    if (port === null) {
      setError("调试端口必须是 1 到 65535 之间的整数");
      return;
    }
    if (pluginError) {
      setError(pluginError);
      return;
    }
    setSaving(true);
    setError(null);
    try {
      // The settings are read again before the write, so the write carries
      // every key of the file and only the fields of the form are changed.
      const fresh = await getSettings();
      await saveSettings({
        ...fresh,
        homeURL: form.homeURL,
        debugPort: port,
        restrictWebRTC: form.restrictWebRTC,
        disableNotifications: form.disableNotifications,
        ignoreCertificateErrors: form.ignoreCertificateErrors,
        useTestType: form.useTestType,
        colorizeBrowserInstances: form.colorizeBrowserInstances,
        autoConnectYakit: form.autoConnectYakit,
        additionalFlags: form.additionalFlags,
        defaultPluginIDs: pluginIDs,
        mcpAutoStart: form.mcpAutoStart,
      });
      // The page shows what was really written.
      const written = await getSettings();
      setSettings(written);
      setForm(toForm(written));
      setNotice("已保存");
    } catch (caught) {
      setError(toMessage(caught));
    } finally {
      setSaving(false);
    }
  };

  /** Turn the autostart on or off, and keep the state the backend answers. */
  const handleAutostart = async () => {
    if (!autostart || autostart === "unavailable") return;
    setAutostartBusy(true);
    setAutostartError(null);
    try {
      const state = await setAutostartEnabled(autostart !== "enabled");
      // The state of the backend is the truth, not the guess of the page.
      setAutostart(state);
    } catch (caught) {
      setAutostartError(toMessage(caught));
    } finally {
      setAutostartBusy(false);
    }
  };

  return (
    <section className="flex flex-col gap-6">
      <header className="flex flex-col gap-1">
        <h1 className="text-2xl font-semibold tracking-tight">设置</h1>
        <p className="text-sm text-muted-foreground">
          调整应用的启动方式、浏览器的行为，并查看最近的日志。
        </p>
      </header>

      {error ? <div className="text-sm text-destructive">{error}</div> : null}
      {notice ? <div className="text-sm text-muted-foreground">{notice}</div> : null}

      {loading ? (
        <div className="text-sm text-muted-foreground">加载中…</div>
      ) : loadError ? (
        <div className="flex flex-col gap-2">
          <p className="text-sm text-destructive">读取设置失败：{loadError}</p>
          <div>
            <Button variant="outline" size="sm" onClick={() => void load()}>
              重试
            </Button>
          </div>
        </div>
      ) : !form ? (
        <div className="text-sm text-muted-foreground">暂无设置数据。</div>
      ) : (
        <div className="flex flex-col gap-6">
          <section className="flex flex-col gap-4 rounded-lg border border-border bg-card p-4">
            <h2 className="text-base font-medium">应用设置</h2>

            <div className="flex flex-col gap-4">
              <h3 className="text-sm font-medium text-muted-foreground">常规</h3>

              <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                <Field id="home-url" label="主页地址">
                  <input
                    id="home-url"
                    className={INPUT_CLASS}
                    type="text"
                    value={form.homeURL}
                    onChange={(event) =>
                      setForm((current) =>
                        current ? { ...current, homeURL: event.target.value } : current,
                      )
                    }
                  />
                </Field>

                <Field id="debug-port" label="调试端口" error={portError}>
                  <input
                    id="debug-port"
                    className={INPUT_CLASS}
                    type="number"
                    min={1}
                    max={65535}
                    value={form.debugPort}
                    onChange={(event) =>
                      setForm((current) =>
                        current ? { ...current, debugPort: event.target.value } : current,
                      )
                    }
                  />
                </Field>
              </div>

              <SwitchRow
                id="mcp-auto-start"
                label="MCP 自动启动"
                hint="应用启动时一起启动 MCP 服务。"
                checked={form.mcpAutoStart}
                onChange={() =>
                  setForm((current) =>
                    current ? { ...current, mcpAutoStart: !current.mcpAutoStart } : current,
                  )
                }
              />
            </div>

            <div className="flex flex-col gap-4">
              <h3 className="text-sm font-medium text-muted-foreground">浏览器行为</h3>

              <SwitchRow
                id="restrict-webrtc"
                label="限制 WebRTC"
                checked={form.restrictWebRTC}
                onChange={() =>
                  setForm((current) =>
                    current ? { ...current, restrictWebRTC: !current.restrictWebRTC } : current,
                  )
                }
              />

              <SwitchRow
                id="disable-notifications"
                label="禁用通知"
                checked={form.disableNotifications}
                onChange={() =>
                  setForm((current) =>
                    current
                      ? { ...current, disableNotifications: !current.disableNotifications }
                      : current,
                  )
                }
              />

              <SwitchRow
                id="ignore-certificate-errors"
                label="忽略证书错误"
                checked={form.ignoreCertificateErrors}
                onChange={() =>
                  setForm((current) =>
                    current
                      ? { ...current, ignoreCertificateErrors: !current.ignoreCertificateErrors }
                      : current,
                  )
                }
              />

              <SwitchRow
                id="use-test-type"
                label="使用测试类型"
                checked={form.useTestType}
                onChange={() =>
                  setForm((current) =>
                    current ? { ...current, useTestType: !current.useTestType } : current,
                  )
                }
              />

              <SwitchRow
                id="colorize-browser-instances"
                label="实例按身份着色"
                checked={form.colorizeBrowserInstances}
                onChange={() =>
                  setForm((current) =>
                    current
                      ? { ...current, colorizeBrowserInstances: !current.colorizeBrowserInstances }
                      : current,
                  )
                }
              />

              <SwitchRow
                id="auto-connect-yakit"
                label="自动连接 Yakit"
                hint="Linux 版暂不支持自动连接 Yakit（仅 macOS / Windows 版提供）。"
                disabled
                checked={form.autoConnectYakit}
                onChange={() =>
                  setForm((current) =>
                    current ? { ...current, autoConnectYakit: !current.autoConnectYakit } : current,
                  )
                }
              />
            </div>

            <div className="flex flex-col gap-4">
              <h3 className="text-sm font-medium text-muted-foreground">高级</h3>

              <Field
                id="additional-flags"
                label="额外启动参数"
                hint="每行一个参数，参数必须以 -- 开头；--user-data-dir、--remote-debugging-port、--proxy-server 等前缀会被拒绝。"
              >
                <textarea
                  id="additional-flags"
                  className={`${INPUT_CLASS} h-auto min-h-20 py-1.5 font-mono`}
                  value={form.additionalFlags}
                  onChange={(event) =>
                    setForm((current) =>
                      current ? { ...current, additionalFlags: event.target.value } : current,
                    )
                  }
                />
              </Field>

              <Field
                id="default-plugin-ids"
                label="默认插件"
                hint="插件 ID 用逗号分隔，ID 是 UUID，大小写不敏感。"
                error={pluginError}
              >
                <input
                  id="default-plugin-ids"
                  className={`${INPUT_CLASS} font-mono`}
                  type="text"
                  value={form.defaultPluginIDs}
                  placeholder="00000000-0000-0000-0000-000000000000"
                  onChange={(event) =>
                    setForm((current) =>
                      current ? { ...current, defaultPluginIDs: event.target.value } : current,
                    )
                  }
                />
              </Field>

              <Field id="profile-root-path" label="配置目录" hint="浏览器配置文件的根目录。">
                <input
                  id="profile-root-path"
                  className={`${INPUT_CLASS} font-mono`}
                  type="text"
                  value={settings?.profileRootPath ?? ""}
                  disabled
                />
              </Field>
            </div>

            <div className="flex items-center gap-2">
              <Button
                onClick={handleSave}
                disabled={saving || portError !== null || pluginError !== null}
              >
                {saving ? "保存中…" : "保存设置"}
              </Button>
            </div>
          </section>

          <section className="flex flex-col gap-4 rounded-lg border border-border bg-card p-4">
            <h2 className="text-base font-medium">自启动</h2>

            <SwitchRow
              id="autostart"
              label="开机自动启动"
              hint={
                autostart === "unavailable"
                  ? "当前环境不支持自启动"
                  : "在登录时启动应用。"
              }
              checked={autostart === "enabled"}
              disabled={autostart === null || autostart === "unavailable" || autostartBusy}
              onChange={handleAutostart}
            />

            {autostartError ? (
              <div className="text-sm text-destructive">{autostartError}</div>
            ) : null}

            <p className="text-xs text-muted-foreground">
              状态只判断桌面条目文件是否存在，不读取条目内的开关值。
            </p>
          </section>

          <section className="flex flex-col gap-4 rounded-lg border border-border bg-card p-4">
            <div className="flex items-center justify-between">
              <h2 className="text-base font-medium">诊断日志</h2>
              <Button
                variant="outline"
                size="sm"
                onClick={() => void loadDiagnostics()}
                disabled={diagnosticsLoading}
              >
                {diagnosticsLoading ? "刷新中…" : "刷新"}
              </Button>
            </div>

            {diagnosticsError ? (
              <div className="text-sm text-destructive">{diagnosticsError}</div>
            ) : null}

            {diagnosticsLoading && diagnostics.length === 0 ? (
              <div className="text-sm text-muted-foreground">加载中…</div>
            ) : diagnostics.length === 0 ? (
              <div className="text-sm text-muted-foreground">暂无日志</div>
            ) : (
              <div className="overflow-x-auto">
                <table className="w-full border-collapse text-sm">
                  <thead>
                    <tr className="border-b border-border text-left text-muted-foreground">
                      <th className="px-2 py-1 font-medium">时间</th>
                      <th className="px-2 py-1 font-medium">级别</th>
                      <th className="px-2 py-1 font-medium">事件</th>
                      <th className="px-2 py-1 font-medium">消息</th>
                    </tr>
                  </thead>
                  <tbody>
                    {diagnostics.map((entry, index) => (
                      <tr key={`${entry.timestamp}-${entry.event}-${index}`} className="border-b border-border">
                        <td className="px-2 py-1 align-top font-mono text-xs whitespace-nowrap">
                          {entry.timestamp}
                        </td>
                        <td className="px-2 py-1 align-top whitespace-nowrap">
                          {LEVEL_LABEL[entry.level] ?? entry.level}
                        </td>
                        <td className="px-2 py-1 align-top">{entry.event}</td>
                        <td className="px-2 py-1 align-top" title={entry.message}>
                          {entry.message.length > 200 ? `${entry.message.slice(0, 200)}…` : entry.message}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
          </section>

          <section className="flex flex-col gap-4 rounded-lg border border-border bg-card p-4">
            <h2 className="text-base font-medium">MCP 端点</h2>

            <div className="flex flex-col gap-2 text-sm">
              <div className="flex flex-col gap-1">
                <span className="font-medium">实例端</span>
                <span className="font-mono text-xs break-all text-muted-foreground">
                  http://127.0.0.1:19222/mcp
                </span>
                <span className="text-xs text-muted-foreground">
                  工具：list_browser_runtimes、list_browser_instances、open_browser_instance、
                  focus_browser_instance、stop_browser_instance
                </span>
              </div>

              <div className="flex flex-col gap-1">
                <span className="font-medium">页面端</span>
                <span className="font-mono text-xs break-all text-muted-foreground">
                  http://127.0.0.1:51373/mcp
                </span>
                <span className="text-xs text-muted-foreground">
                  工具：list_instances、get_cdp_info、get_page_content、evaluate_javascript
                </span>
                <span className="text-xs text-muted-foreground">
                  需要 Bearer token，令牌在 &lt;data_dir&gt;/token 中。
                </span>
              </div>
            </div>
          </section>
        </div>
      )}
    </section>
  );
}
