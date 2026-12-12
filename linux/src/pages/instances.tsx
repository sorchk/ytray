import { useCallback, useEffect, useMemo, useState, type FormEvent } from "react";

import { Button } from "@/components/ui/button";
import {
  Sheet,
  SheetContent,
  SheetDescription,
  SheetFooter,
  SheetHeader,
  SheetTitle,
} from "@/components/ui/sheet";
import { focusInstance, listInstances, listRuntimes, openInstance, stopInstance } from "@/lib/api";
import type { InstanceInfo, InstanceStatus, RuntimeInfo } from "@/lib/types";
import { toMessage } from "@/lib/utils";

/**
 * The colours of the identity badges.
 *
 * The table is the palette of the core (`linux/core/src/identity.rs`, the
 * `PALETTE` constant, lines 48-79): the orange of YTray, blue, green,
 * violet, magenta and teal.
 */
const IDENTITY_PALETTE: readonly (readonly [number, number, number])[] = [
  [242, 98, 21],
  [37, 99, 235],
  [22, 163, 74],
  [124, 58, 237],
  [190, 24, 93],
  [15, 118, 110],
];

/**
 * The colour of an identity badge.
 *
 * The algorithm is the one of the core, `identity_color` in
 * `linux/core/src/identity.rs` (lines 90-107):
 *
 * ```text
 * let ordinal = badge.uppercased().unicodeScalars.reduce(0) { partial, scalar in
 *     let letter = max(1, min(26, Int(scalar.value) - 64))
 *     return partial * 26 + letter
 * }
 * return palette[(max(1, ordinal) - 1) % palette.count]
 * ```
 *
 * The badge is upper cased first, every scalar of the result is clamped into
 * the letters `A` to `Z` (the clamp is applied to *every* scalar, so the
 * digit `1` is the letter `A` and the brace `{` is the letter `Z`), and the
 * letters form a base 26 number that points at the palette. The empty badge
 * has the ordinal 0 and is the first colour of the palette.
 *
 * The ordinal is a `u64` in the core, and the core **saturates** instead of
 * overflowing (`saturating_mul(26).saturating_add(letter)`), so the ceiling
 * is `u64::MAX` (2^64-1) and not `Number.MAX_SAFE_INTEGER` (2^53-1). The
 * ordinal is therefore computed with `BigInt`, and the saturation is checked
 * before the multiplication, so a long badge gives the very same colour as
 * the core.
 */
export function identityColor(badge: string): string {
  // The ceiling of the core: `u64::MAX`.
  const ceiling = (1n << 64n) - 1n;
  let ordinal = 0n;
  for (const character of badge.toUpperCase()) {
    const scalar = character.codePointAt(0) ?? 0;
    const letter = BigInt(Math.min(26, Math.max(1, scalar - 64)));
    // The core saturates instead of overflowing (identity.rs, lines 101):
    // `partial.saturating_mul(26).saturating_add(letter)`.
    ordinal = ordinal > (ceiling - letter) / 26n ? ceiling : ordinal * 26n + letter;
  }
  // The modulo is done on the `BigInt`, so the precision of a `number` never
  // touches the index.
  const base = ordinal > 1n ? ordinal : 1n;
  const index = Number((base - 1n) % BigInt(IDENTITY_PALETTE.length));
  const [red, green, blue] = IDENTITY_PALETTE[index];
  return `rgb(${red}, ${green}, ${blue})`;
}

/** The word of a status, in Chinese and with the raw value in brackets. */
const STATUS_LABEL: Record<InstanceStatus, string> = {
  running: "运行中 (running)",
  stopped: "已停止 (stopped)",
  failed: "失败 (failed)",
};

/**
 * The class of the badge of a status.
 *
 * The page shell never puts the `dark` class on the root element and the
 * stylesheet defines the dark variant as `&:is(.dark *)`
 * (`linux/src/styles.css`), so a variant of the dark theme would never
 * match anything.
 */
const STATUS_CLASS: Record<InstanceStatus, string> = {
  running: "text-emerald-600",
  stopped: "text-muted-foreground",
  failed: "text-destructive",
};

/** The word of a runtime kind, in Chinese and with the raw value in brackets. */
const KIND_LABEL: Record<string, string> = {
  chrome: "Chrome (chrome)",
  chromeBeta: "Chrome Beta (chromeBeta)",
  chromium: "Chromium (chromium)",
  edge: "Edge (edge)",
  chromeForTesting: "Chrome for Testing (chromeForTesting)",
};

/** The text of a moment, or the dash of a missing value. */
function formatMoment(moment: string | null | undefined): string {
  return moment && moment.length > 0 ? moment : "—";
}

/** The text of a page, or the dash of a missing value. */
function formatPage(value: string | null | undefined): string {
  return value && value.length > 0 ? value : "—";
}

export default function InstancesPage() {
  const [instances, setInstances] = useState<InstanceInfo[]>([]);
  const [runtimes, setRuntimes] = useState<RuntimeInfo[]>([]);
  const [loading, setLoading] = useState(true);
  // The two loaders keep their own error: the failure of one of them must
  // never hide the failure of the other.
  const [instancesError, setInstancesError] = useState<string | null>(null);
  const [runtimesError, setRuntimesError] = useState<string | null>(null);
  // The error of an action of the user (open, focus, stop).
  const [actionError, setActionError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);

  // The history switch: the list is asked again with or without the history.
  const [includeHistory, setIncludeHistory] = useState(false);
  // The automatic refresh: every five seconds, and off by default.
  const [autoRefresh, setAutoRefresh] = useState(false);

  // The form of a new instance.
  const [url, setUrl] = useState("");
  const [runtimeId, setRuntimeId] = useState("");
  // The launch mode: without a proxy by default, like the macOS launch
  // wizard (`usePresetProxy = false`). A new machine has no proxy listening
  // on the preset address, so the default must be the direct connection.
  const [useProxy, setUseProxy] = useState(false);
  const [opening, setOpening] = useState(false);

  // The instance the confirmation sheet waits for.
  const [stopTarget, setStopTarget] = useState<InstanceInfo | null>(null);
  const [stopping, setStopping] = useState(false);

  const loadInstances = useCallback(async () => {
    setLoading(true);
    try {
      const list = await listInstances(includeHistory);
      setInstances(list);
      setInstancesError(null);
    } catch (caught) {
      setInstancesError(toMessage(caught));
    } finally {
      setLoading(false);
    }
  }, [includeHistory]);

  const loadRuntimes = useCallback(async () => {
    try {
      const list = await listRuntimes();
      setRuntimes(list);
      setRuntimesError(null);
    } catch (caught) {
      setRuntimesError(toMessage(caught));
    }
  }, []);

  useEffect(() => {
    void loadInstances();
  }, [loadInstances]);

  useEffect(() => {
    void loadRuntimes();
  }, [loadRuntimes]);

  // The automatic refresh: the interval is cleared when the switch is turned
  // off and when the page is left.
  useEffect(() => {
    if (!autoRefresh) return;
    const timer = window.setInterval(() => {
      void loadInstances();
    }, 5000);
    return () => window.clearInterval(timer);
  }, [autoRefresh, loadInstances]);

  // The success hint disappears on its own.
  useEffect(() => {
    if (!notice) return;
    const timer = window.setTimeout(() => setNotice(null), 3000);
    return () => window.clearTimeout(timer);
  }, [notice]);

  const running = useMemo(
    () => instances.filter((instance) => instance.status === "running"),
    [instances],
  );
  const history = useMemo(
    () => instances.filter((instance) => instance.status !== "running"),
    [instances],
  );

  const handleOpen = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const target = url.trim();
    if (target.length === 0) {
      setActionError("请输入要打开的地址");
      return;
    }
    setOpening(true);
    setActionError(null);
    try {
      const outcome = await openInstance({
        url: target,
        // No runtime picked: the field is left out, never an empty string.
        runtimeId: runtimeId.length > 0 ? runtimeId : undefined,
        useProxy,
      });
      setUrl("");
      setNotice(`实例已打开（${outcome.launchStatus}）`);
      await loadInstances();
    } catch (caught) {
      setActionError(toMessage(caught));
    } finally {
      setOpening(false);
    }
  };

  const handleFocus = async (instance: InstanceInfo) => {
    setActionError(null);
    try {
      await focusInstance(instance.id);
      setNotice(`已聚焦 ${instance.name}`);
    } catch (caught) {
      setActionError(toMessage(caught));
    }
  };

  const handleStop = async () => {
    if (!stopTarget) return;
    const target = stopTarget;
    setStopping(true);
    setActionError(null);
    try {
      await stopInstance(target.id);
      setStopTarget(null);
      setNotice(`已停止 ${target.name}`);
      await loadInstances();
    } catch (caught) {
      setActionError(toMessage(caught));
    } finally {
      setStopping(false);
    }
  };

  const noRuntimes = runtimes.length === 0;

  return (
    <section className="flex flex-col gap-6">
      <header className="flex flex-col gap-1">
        <h1 className="text-2xl font-semibold tracking-tight">实例</h1>
        <p className="text-sm text-muted-foreground">
          打开新的浏览器实例，查看运行中的实例与历史记录。
        </p>
      </header>

      <section className="flex flex-col gap-3 rounded-lg border border-border bg-card p-4">
        <h2 className="text-base font-medium">打开新实例</h2>
        <form className="flex flex-col gap-3" onSubmit={handleOpen}>
          <div className="flex flex-col gap-1">
            <label className="text-sm font-medium" htmlFor="instance-url">
              地址
            </label>
            <input
              id="instance-url"
              className="h-8 rounded-lg border border-border bg-background px-2.5 text-sm outline-none focus-visible:border-ring focus-visible:ring-3 focus-visible:ring-ring/50"
              type="text"
              value={url}
              placeholder="https://example.com 或 about:blank"
              onChange={(event) => setUrl(event.target.value)}
              disabled={noRuntimes}
            />
            <p className="text-xs text-muted-foreground">支持 http、https 与 about:blank。</p>
          </div>

          <div className="flex flex-col gap-1">
            <label className="text-sm font-medium" htmlFor="instance-runtime">
              运行时
            </label>
            <select
              id="instance-runtime"
              className="h-8 rounded-lg border border-border bg-background px-2.5 text-sm outline-none focus-visible:border-ring focus-visible:ring-3 focus-visible:ring-ring/50"
              value={runtimeId}
              onChange={(event) => setRuntimeId(event.target.value)}
              disabled={noRuntimes}
            >
              <option value="">自动选择（使用默认运行时）</option>
              {runtimes.map((runtime) => (
                <option key={runtime.id} value={runtime.id}>
                  {runtime.name} {runtime.version}
                </option>
              ))}
            </select>
            {runtimesError ? (
              <p className="text-xs text-destructive">运行时加载失败</p>
            ) : noRuntimes ? (
              <p className="text-xs text-destructive">未发现运行时</p>
            ) : null}
          </div>

          <div className="flex flex-col gap-1">
            <label className="flex items-center gap-2 text-sm">
              <input
                type="checkbox"
                checked={useProxy}
                onChange={(event) => setUseProxy(event.target.checked)}
                disabled={noRuntimes}
              />
              使用 HTTP 代理启动
            </label>
            <p className="text-xs text-muted-foreground">
              启动方式：{useProxy ? "使用 HTTP 代理启动" : "无代理（直连）"}
            </p>
          </div>

          <div className="flex items-center gap-2">
            <Button type="submit" disabled={noRuntimes || opening || url.trim().length === 0}>
              {opening ? "打开中…" : "打开"}
            </Button>
          </div>
        </form>
      </section>

      <div className="flex flex-wrap items-center gap-6 text-sm">
        <label className="flex items-center gap-2">
          <input
            type="checkbox"
            checked={includeHistory}
            onChange={(event) => setIncludeHistory(event.target.checked)}
          />
          显示已停止实例
        </label>
        <label className="flex items-center gap-2">
          <input
            type="checkbox"
            checked={autoRefresh}
            onChange={(event) => setAutoRefresh(event.target.checked)}
          />
          每 5 秒刷新
        </label>
      </div>

      {instancesError ? (
        <div className="text-sm text-destructive">实例加载失败：{instancesError}</div>
      ) : null}
      {runtimesError ? (
        <div className="text-sm text-destructive">运行时加载失败：{runtimesError}</div>
      ) : null}
      {actionError ? <div className="text-sm text-destructive">{actionError}</div> : null}
      {notice ? <div className="text-sm text-muted-foreground">{notice}</div> : null}

      {loading ? (
        <div className="text-sm text-muted-foreground">加载中…</div>
      ) : running.length === 0 && history.length === 0 ? (
        // A failed load is not an empty list: the error above says why.
        instancesError ? null : <div className="text-sm text-muted-foreground">暂无实例</div>
      ) : (
        <div className="flex flex-col gap-6">
          {running.length > 0 ? (
            <InstanceGroup title="运行中" instances={running} onFocus={handleFocus} onStop={setStopTarget} />
          ) : null}
          {history.length > 0 ? (
            <InstanceGroup title="历史" instances={history} onFocus={handleFocus} onStop={setStopTarget} />
          ) : null}
        </div>
      )}

      <Sheet
        open={stopTarget !== null}
        onOpenChange={(open) => {
          if (!open) setStopTarget(null);
        }}
      >
        <SheetContent side="right">
          <SheetHeader>
            <SheetTitle>停止实例</SheetTitle>
            <SheetDescription>
              确定要停止「{stopTarget?.name ?? ""}」吗？该操作会关闭浏览器的窗口。
            </SheetDescription>
          </SheetHeader>
          <SheetFooter>
            <div className="flex gap-2">
              <Button variant="outline" onClick={() => setStopTarget(null)}>
                取消
              </Button>
              <Button variant="destructive" onClick={handleStop} disabled={stopping}>
                {stopping ? "停止中…" : "停止"}
              </Button>
            </div>
          </SheetFooter>
        </SheetContent>
      </Sheet>
    </section>
  );
}

interface InstanceGroupProps {
  title: string;
  instances: InstanceInfo[];
  onFocus: (instance: InstanceInfo) => void;
  onStop: (instance: InstanceInfo) => void;
}

/** One group of instances: the ones that run, or the ones of the history. */
function InstanceGroup({ title, instances, onFocus, onStop }: InstanceGroupProps) {
  return (
    <section className="flex flex-col gap-2">
      <h2 className="text-sm font-medium text-muted-foreground">
        {title}（{instances.length}）
      </h2>
      <ul className="flex flex-col gap-2">
        {instances.map((instance) => (
          <li key={instance.id}>
            <InstanceCard instance={instance} onFocus={onFocus} onStop={onStop} />
          </li>
        ))}
      </ul>
    </section>
  );
}

interface InstanceCardProps {
  instance: InstanceInfo;
  onFocus: (instance: InstanceInfo) => void;
  onStop: (instance: InstanceInfo) => void;
}

/** One instance: its name, its state, its runtime and its page. */
function InstanceCard({ instance, onFocus, onStop }: InstanceCardProps) {
  return (
    <article className="flex flex-col gap-3 rounded-lg border border-border bg-card p-4">
      <div className="flex flex-wrap items-center gap-3">
        <span
          className="inline-block size-3 shrink-0 rounded-full"
          style={{ backgroundColor: identityColor(instance.identityBadge) }}
          title={`身份色：${instance.identityBadge || "—"}`}
          aria-hidden="true"
        />
        <h3 className="text-base font-medium">{instance.name}</h3>
        <span className="text-xs text-muted-foreground">{instance.identityBadge || "—"}</span>
        <span className={`text-sm ${STATUS_CLASS[instance.status] ?? "text-muted-foreground"}`}>
          {STATUS_LABEL[instance.status] ?? instance.status}
        </span>
      </div>

      <dl className="grid grid-cols-1 gap-x-6 gap-y-1 text-sm sm:grid-cols-2">
        <div className="flex gap-2">
          <dt className="text-muted-foreground">运行时</dt>
          <dd>
            {instance.runtimeName} {instance.runtimeVersion}
            {instance.runtimeKind ? ` · ${KIND_LABEL[instance.runtimeKind] ?? instance.runtimeKind}` : ""}
          </dd>
        </div>
        <div className="flex gap-2">
          <dt className="text-muted-foreground">调试端口</dt>
          <dd>{instance.debugPort}</dd>
        </div>
        <div className="flex gap-2">
          <dt className="text-muted-foreground">启动时间</dt>
          <dd>{formatMoment(instance.startedAt)}</dd>
        </div>
        <div className="flex gap-2">
          <dt className="text-muted-foreground">页面标题</dt>
          <dd className="truncate">{formatPage(instance.lastPageTitle)}</dd>
        </div>
        <div className="flex gap-2 sm:col-span-2">
          <dt className="text-muted-foreground">页面地址</dt>
          <dd className="truncate">{formatPage(instance.lastPageURL)}</dd>
        </div>
      </dl>

      <div className="flex flex-wrap items-center gap-3">
        <span
          className="truncate font-mono text-xs text-muted-foreground"
          title={instance.id}
        >
          {instance.id}
        </span>
        <div className="ml-auto flex gap-2">
          <Button
            variant="outline"
            size="sm"
            disabled={instance.status !== "running"}
            onClick={() => onFocus(instance)}
          >
            聚焦
          </Button>
          <Button variant="destructive" size="sm" onClick={() => onStop(instance)}>
            停止
          </Button>
        </div>
      </div>
    </article>
  );
}
