import { useCallback, useEffect, useMemo, useState, type ReactNode } from "react";

import { Button } from "@/components/ui/button";
import { getSettings, saveSettings } from "@/lib/api";
import type { ProxyPreset, SettingsInfo } from "@/lib/types";
import { toMessage } from "@/lib/utils";

/** The class of the text fields of the page. */
const INPUT_CLASS =
  "h-8 w-full rounded-lg border border-border bg-background px-2.5 text-sm outline-none focus-visible:border-ring focus-visible:ring-3 focus-visible:ring-ring/50 disabled:cursor-not-allowed disabled:opacity-60";

/** The class of the label of a field. */
const LABEL_CLASS = "text-sm font-medium";

/** The parts of a proxy address. */
interface ProxyParts {
  scheme: "http" | "https";
  host: string;
  port: number;
}

/** The editable part of the proxy settings. */
interface ProxyForm {
  presetProxyServer: string;
  presetProxyScheme: "http" | "https";
  presetProxyHost: string;
  presetProxyPort: string;
  presetProxyUsername: string;
  presetProxyPassword: string;
  presetProxyRemark: string;
  presetProxyCheckTarget: string;
}

/**
 * The editable part of a settings object.
 *
 * The port is kept as text: an empty field is not a number, and the field
 * must be able to show what the user typed instead of a `NaN`.
 */
function toForm(settings: SettingsInfo): ProxyForm {
  return {
    presetProxyServer: settings.presetProxyServer,
    presetProxyScheme: settings.presetProxyScheme,
    presetProxyHost: settings.presetProxyHost,
    presetProxyPort: String(settings.presetProxyPort),
    presetProxyUsername: settings.presetProxyUsername,
    presetProxyPassword: settings.presetProxyPassword,
    presetProxyRemark: settings.presetProxyRemark,
    presetProxyCheckTarget: settings.presetProxyCheckTarget,
  };
}

/**
 * Read the parts of a proxy address.
 *
 * The address is read with the URL parser of the browser, so `http://host:8083`
 * gives the scheme, the host and the port. An address that cannot be read —
 * a missing scheme, a scheme that is not HTTP, a host that is empty — answers
 * nothing, so the caller keeps the parts it has.
 */
function parseProxyAddress(server: string): ProxyParts | null {
  const text = server.trim();
  if (text.length === 0) return null;
  let url: URL;
  try {
    url = new URL(text);
  } catch {
    return null;
  }
  const scheme = url.protocol.replace(/:$/, "");
  if (scheme !== "http" && scheme !== "https") return null;
  const host = url.hostname;
  if (host.length === 0) return null;
  const port = url.port.length > 0 ? Number(url.port) : scheme === "https" ? 443 : 80;
  if (!Number.isInteger(port) || port < 1 || port > 65535) return null;
  return { scheme, host, port };
}

/**
 * Build a proxy address out of its parts.
 *
 * The core builds the address the same way when it reads the settings, so the
 * address of the page and the stored one stay the same.
 */
function buildProxyAddress(scheme: "http" | "https", host: string, port: number): string {
  const name = host.trim();
  if (name.length === 0) return "";
  const bracketed = name.includes(":") && !name.startsWith("[") ? `[${name}]` : name;
  return `${scheme}://${bracketed}:${port}`;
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

/** Whether two texts are the same, whatever their case. */
function sameText(left: string, right: string): boolean {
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

export default function ProxyPage() {
  // The settings as they are read from the backend: they are the base of
  // every save, so no key of the file is lost.
  const [settings, setSettings] = useState<SettingsInfo | null>(null);
  // The form: what the user is editing.
  const [form, setForm] = useState<ProxyForm | null>(null);
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // The reason the settings could not be read: it is the reason of the
  // failure state of the page, and not the reason of a failed save.
  const [loadError, setLoadError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);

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

  useEffect(() => {
    void load();
  }, [load]);

  // The success hint disappears on its own.
  useEffect(() => {
    if (!notice) return;
    const timer = window.setTimeout(() => setNotice(null), 3000);
    return () => window.clearTimeout(timer);
  }, [notice]);

  /** The presets the user used last, without the ones that are the same. */
  const presets = useMemo(() => {
    const seen = new Set<string>();
    return (settings?.recentProxyPresets ?? []).filter((preset) => {
      const key = preset.id.toLowerCase();
      if (seen.has(key)) return false;
      seen.add(key);
      return true;
    });
  }, [settings]);

  /** The port of the form, when it is a usable one. */
  const port = form ? parsePort(form.presetProxyPort) : null;

  /** The error of the port field, when the port is not usable. */
  const portError = form && port === null ? "端口必须是 1 到 65535 之间的整数" : null;

  /** Whether the address of the form can be read. */
  const serverReadable = form ? parseProxyAddress(form.presetProxyServer) !== null : false;

  /** Change the address, and the parts that can be read from it. */
  const handleServerChange = (value: string) => {
    setForm((current) => {
      if (!current) return current;
      const parts = parseProxyAddress(value);
      if (!parts) return { ...current, presetProxyServer: value };
      return {
        ...current,
        presetProxyServer: value,
        presetProxyScheme: parts.scheme,
        presetProxyHost: parts.host,
        presetProxyPort: String(parts.port),
      };
    });
  };

  /** Change a part of the address, and rebuild the address out of it. */
  const handlePartsChange = (patch: Partial<ProxyForm>) => {
    setForm((current) => {
      if (!current) return current;
      const next = { ...current, ...patch };
      const port = parsePort(next.presetProxyPort);
      const rebuilt = port === null ? next.presetProxyServer : buildProxyAddress(next.presetProxyScheme, next.presetProxyHost, port);
      return { ...next, presetProxyServer: rebuilt };
    });
  };

  /** Put a preset of the list into the form. */
  const handleFillPreset = (preset: ProxyPreset) => {
    setForm((current) => {
      if (!current) return current;
      const parts = parseProxyAddress(preset.server);
      return {
        ...current,
        presetProxyServer: preset.server,
        presetProxyUsername: preset.username,
        presetProxyPassword: preset.password,
        presetProxyRemark: preset.remark,
        // The core builds the stored address out of the parts, so the parts
        // are read from the address when it can be read. An address that
        // cannot be read leaves the parts of the user alone.
        ...(parts
          ? {
              presetProxyScheme: parts.scheme,
              presetProxyHost: parts.host,
              presetProxyPort: String(parts.port),
            }
          : {}),
      };
    });
    const parts = parseProxyAddress(preset.server);
    setNotice(
      parts
        ? `已填入预设「${preset.remark || preset.server}」`
        : `已填入预设「${preset.remark || preset.server}」，地址无法解析，主机与端口保持不变`,
    );
  };

  /** Put the form back to the values that were read from the backend. */
  const handleReset = () => {
    if (!settings) return;
    setForm(toForm(settings));
    setError(null);
    setNotice("已恢复到最近一次读取的设置");
  };

  /** Write the form to the settings file. */
  const handleSave = async () => {
    if (!form || !settings) return;
    if (port === null) {
      setError("端口必须是 1 到 65535 之间的整数");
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
        presetProxyServer: buildProxyAddress(form.presetProxyScheme, form.presetProxyHost, port),
        presetProxyScheme: form.presetProxyScheme,
        presetProxyHost: form.presetProxyHost,
        presetProxyPort: port,
        presetProxyUsername: form.presetProxyUsername,
        presetProxyPassword: form.presetProxyPassword,
        presetProxyRemark: form.presetProxyRemark,
        presetProxyCheckTarget: form.presetProxyCheckTarget,
      });
      // The core builds the stored address out of the parts, so the page
      // shows what was really written.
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

  const liveProxy = settings;

  return (
    <section className="flex flex-col gap-6">
      <header className="flex flex-col gap-1">
        <h1 className="text-2xl font-semibold tracking-tight">代理</h1>
        <p className="text-sm text-muted-foreground">
          编辑预设代理的地址与账号，或从最近使用的预设里挑一个。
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
            <h2 className="text-base font-medium">预设代理</h2>

            <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
              <Field
                id="preset-server"
                label="预设服务器地址"
                hint={
                  serverReadable
                    ? "形如 http://host:port，保存时按主机、端口与协议重新生成。"
                    : "地址无法解析，保存时按主机、端口与协议重新生成。"
                }
              >
                <input
                  id="preset-server"
                  className={INPUT_CLASS}
                  type="text"
                  value={form.presetProxyServer}
                  placeholder="http://127.0.0.1:8083"
                  onChange={(event) => handleServerChange(event.target.value)}
                />
              </Field>

              <Field id="preset-scheme" label="预设协议">
                <select
                  id="preset-scheme"
                  className={INPUT_CLASS}
                  value={form.presetProxyScheme}
                  onChange={(event) =>
                    handlePartsChange({
                      presetProxyScheme: event.target.value as "http" | "https",
                    })
                  }
                >
                  <option value="http">HTTP (http)</option>
                  <option value="https">HTTPS (https)</option>
                </select>
              </Field>

              <Field id="preset-host" label="预设主机">
                <input
                  id="preset-host"
                  className={INPUT_CLASS}
                  type="text"
                  value={form.presetProxyHost}
                  placeholder="127.0.0.1"
                  onChange={(event) => handlePartsChange({ presetProxyHost: event.target.value })}
                />
              </Field>

              <Field id="preset-port" label="预设端口" error={portError}>
                <input
                  id="preset-port"
                  className={INPUT_CLASS}
                  type="number"
                  min={1}
                  max={65535}
                  value={form.presetProxyPort}
                  onChange={(event) => handlePartsChange({ presetProxyPort: event.target.value })}
                />
              </Field>

              <Field id="preset-username" label="预设用户名">
                <input
                  id="preset-username"
                  className={INPUT_CLASS}
                  type="text"
                  value={form.presetProxyUsername}
                  onChange={(event) =>
                    setForm((current) =>
                      current ? { ...current, presetProxyUsername: event.target.value } : current,
                    )
                  }
                />
              </Field>

              <Field id="preset-password" label="预设密码">
                <input
                  id="preset-password"
                  className={INPUT_CLASS}
                  type="password"
                  value={form.presetProxyPassword}
                  onChange={(event) =>
                    setForm((current) =>
                      current ? { ...current, presetProxyPassword: event.target.value } : current,
                    )
                  }
                />
              </Field>

              <Field id="preset-remark" label="预设备注">
                <input
                  id="preset-remark"
                  className={INPUT_CLASS}
                  type="text"
                  value={form.presetProxyRemark}
                  onChange={(event) =>
                    setForm((current) =>
                      current ? { ...current, presetProxyRemark: event.target.value } : current,
                    )
                  }
                />
              </Field>

              <Field
                id="preset-check-target"
                label="检查目标"
                hint="Linux 版暂未接入代理连通性检测；这里填写的地址仅会被保存，不会发起检测。"
              >
                <input
                  id="preset-check-target"
                  className={INPUT_CLASS}
                  type="text"
                  value={form.presetProxyCheckTarget}
                  onChange={(event) =>
                    setForm((current) =>
                      current
                        ? { ...current, presetProxyCheckTarget: event.target.value }
                        : current,
                    )
                  }
                />
              </Field>
            </div>

            <div className="flex items-center gap-2">
              <Button onClick={handleSave} disabled={saving || portError !== null}>
                {saving ? "保存中…" : "保存"}
              </Button>
              <Button variant="outline" onClick={handleReset} disabled={saving}>
                重置
              </Button>
            </div>
          </section>

          <section className="flex flex-col gap-4 rounded-lg border border-border bg-card p-4">
            <h2 className="text-base font-medium">实时代理（只读）</h2>

            <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
              <Field id="live-server" label="代理服务器">
                <input
                  id="live-server"
                  className={INPUT_CLASS}
                  type="text"
                  value={liveProxy?.proxyServer ?? ""}
                  disabled
                />
              </Field>

              <Field id="live-username" label="代理用户名">
                <input
                  id="live-username"
                  className={INPUT_CLASS}
                  type="text"
                  value={liveProxy?.proxyUsername ?? ""}
                  disabled
                />
              </Field>

              <Field id="live-password" label="代理密码">
                <input
                  id="live-password"
                  className={INPUT_CLASS}
                  type="password"
                  value=""
                  placeholder="不回显"
                  disabled
                />
              </Field>
            </div>

            <p className="text-xs text-muted-foreground">
              实时代理凭据由应用启动参数提供，界面暂不支持修改。
            </p>
          </section>

          <section className="flex flex-col gap-4 rounded-lg border border-border bg-card p-4">
            <h2 className="text-base font-medium">最近使用的预设</h2>

            {presets.length === 0 ? (
              <div className="text-sm text-muted-foreground">暂无最近使用的预设</div>
            ) : (
              <ul className="flex flex-col gap-2">
                {presets.map((preset) => {
                  const current = sameText(preset.server, form.presetProxyServer);
                  return (
                    <li key={preset.id}>
                      <article className="flex flex-wrap items-center gap-3 rounded-lg border border-border p-3">
                        <div className="flex min-w-0 flex-col gap-1">
                          <span className="truncate text-sm font-medium" title={preset.server}>
                            {preset.server || "—"}
                          </span>
                          <span className="text-xs text-muted-foreground">
                            {preset.remark || "无备注"}
                            {preset.username ? ` · ${preset.username}` : ""}
                          </span>
                          <span className="font-mono text-xs text-muted-foreground">
                            {preset.lastUsedAt || "—"}
                          </span>
                        </div>
                        {current ? (
                          <span className="rounded-full border border-border px-2 py-0.5 text-xs text-foreground">
                            当前
                          </span>
                        ) : null}
                        <div className="ml-auto">
                          <Button variant="outline" size="sm" onClick={() => handleFillPreset(preset)}>
                            填入
                          </Button>
                        </div>
                      </article>
                    </li>
                  );
                })}
              </ul>
            )}

            <p className="text-xs text-muted-foreground">
              预设由启动配置写入，暂不支持在此删除。
            </p>
          </section>
        </div>
      )}
    </section>
  );
}
