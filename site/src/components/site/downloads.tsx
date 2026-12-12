"use client";

import * as React from "react";
import { Button } from "@/components/ui/button";
import { cn } from "@/lib/utils";
import { siteConfig } from "@/lib/site";

type AssetKey = "darwin:arm64" | "darwin:amd64" | "windows:amd64" | "windows:386" | "linux:amd64";
export type ProductPlatform = "macos" | "windows";

interface ReleaseAsset {
  platform?: string;
  architecture?: string;
  kind?: string;
  url?: string;
}

interface ReleaseManifest {
  version?: string;
  assets?: ReleaseAsset[];
}

const ASSET_KEYS: AssetKey[] = [
  "darwin:arm64",
  "darwin:amd64",
  "windows:amd64",
  "windows:386",
  "linux:amd64",
];

// Linux publishes two payloads (AppImage and deb) under the same platform and architecture.
// The site links the AppImage, so the asset is picked by kind instead of by the order the
// manifest happens to list the assets in.
const LINUX_APPIMAGE_KIND = "appimage";

function selectAssetUrls(release: ReleaseManifest): Partial<Record<AssetKey, string>> {
  const assets: Partial<Record<AssetKey, string>> = {};
  const selectedKind: Partial<Record<AssetKey, string>> = {};
  release.assets?.forEach((asset) => {
    const key = `${asset.platform}:${asset.architecture}` as AssetKey;
    if (!asset.url?.startsWith("https://aliyun-oss.yaklang.com/ytray/")) return;
    if (!ASSET_KEYS.includes(key)) return;
    const kind = asset.kind ?? "";
    const current = selectedKind[key];
    if (current === undefined || (kind === LINUX_APPIMAGE_KIND && current !== LINUX_APPIMAGE_KIND)) {
      assets[key] = asset.url;
      selectedKind[key] = kind;
    }
  });
  return assets;
}

interface DownloadState {
  version: string;
  assets: Partial<Record<AssetKey, string>>;
  recommended: AssetKey | null;
  productPlatform: ProductPlatform | null;
}

const DownloadContext = React.createContext<DownloadState>({
  version: "最新版",
  assets: {},
  recommended: null,
  productPlatform: null,
});

type DetectedPlatform = AssetKey | "other";

function detectPlatform(): DetectedPlatform {
  const platform = `${navigator.userAgent} ${navigator.platform}`.toLowerCase();
  if (platform.includes("win")) return "windows:amd64";
  if (platform.includes("mac")) return "darwin:arm64";
  // Android user agents mention "Linux" and "arm", so they must be excluded before the
  // Linux branch or they would be served the Linux desktop build.
  if (platform.includes("android")) return "other";
  if (platform.includes("linux")) return "linux:amd64";
  return "other";
}

function productPlatformFor(asset: AssetKey | null): ProductPlatform | null {
  // The product pages only have macOS and Windows variants. Linux ships the same feature set
  // but has no product page of its own yet, so it must not borrow the macOS one.
  if (asset?.startsWith("linux:")) return null;
  return asset?.startsWith("windows:") ? "windows" : "macos";
}

function subscribePlatform(onStoreChange: () => void) {
  // Hydration starts from the platform-neutral server snapshot. Notify once after mounting so
  // useSyncExternalStore reads the real browser platform without rendering both products first.
  const timer = window.setTimeout(onStoreChange, 0);
  return () => window.clearTimeout(timer);
}
const serverPlatformSnapshot = () => null;

export function DownloadProvider({ children }: { children: React.ReactNode }) {
  const detectedPlatform = React.useSyncExternalStore<DetectedPlatform | null>(
    subscribePlatform,
    detectPlatform,
    serverPlatformSnapshot,
  );
  const recommended = detectedPlatform === "other" ? null : detectedPlatform;
  const productPlatform = detectedPlatform === null ? null : productPlatformFor(recommended);
  const [releaseState, setReleaseState] = React.useState<Pick<DownloadState, "version" | "assets">>({
    version: "最新版",
    assets: {},
  });

  React.useEffect(() => {
    const controller = new AbortController();
    fetch(siteConfig.releaseManifest, {
      headers: { Accept: "application/json" },
      signal: controller.signal,
    })
      .then((response) => {
        if (!response.ok) throw new Error(`HTTP ${response.status}`);
        return response.json() as Promise<ReleaseManifest>;
      })
      .then((release) => {
        const assets = selectAssetUrls(release);
        setReleaseState((current) => ({
          ...current,
          version: release.version ? `v${release.version}` : "最新版",
          assets,
        }));
      })
      .catch((error: unknown) => {
        if (error instanceof DOMException && error.name === "AbortError") return;
      });

    return () => controller.abort();
  }, []);

  return (
    <DownloadContext.Provider value={{ ...releaseState, recommended, productPlatform }}>
      {children}
    </DownloadContext.Provider>
  );
}

export function useProductPlatform() {
  return React.useContext(DownloadContext).productPlatform;
}

const labels: Record<AssetKey, string> = {
  "darwin:arm64": "下载 macOS",
  "darwin:amd64": "下载 Intel Mac 版",
  "windows:amd64": "下载 Windows x64",
  "windows:386": "下载 Windows x86",
  "linux:amd64": "下载 Linux 版",
};

// The Linux desktop build is published with 0.3.6. Until the manifest carries a Linux asset
// the button must not promise a download it cannot deliver, and it must say when the build
// becomes available.
const LINUX_PENDING_LABEL = "Linux 版即将推出（0.3.6 起提供）";

export function SmartDownloadButton({
  compact = false,
  className,
}: {
  compact?: boolean;
  className?: string;
}) {
  const { assets, recommended } = React.useContext(DownloadContext);
  const key = recommended ?? "darwin:arm64";
  const href = assets[key] ?? siteConfig.latestRelease;
  const linuxPending = key === "linux:amd64" && !assets[key];
  const label = linuxPending ? LINUX_PENDING_LABEL : recommended ? labels[key] : "下载最新版";

  return (
    <Button
      asChild
      size={compact ? "sm" : "lg"}
      className={cn(
        "rounded-full bg-action px-6 font-normal text-white shadow-none hover:bg-action-hover focus-visible:ring-action/30",
        compact ? "h-9 px-5 text-[13px]" : "h-12 text-[17px]",
        className,
      )}
    >
      <a href={href}>{label}</a>
    </Button>
  );
}

export function ReleaseVersion({ className }: { className?: string }) {
  const { version } = React.useContext(DownloadContext);
  return <span className={className}>{version}</span>;
}

export function AssetDownloadLink({
  asset,
  children,
  className,
}: {
  asset: AssetKey;
  children: React.ReactNode;
  className?: string;
}) {
  const { assets } = React.useContext(DownloadContext);
  return (
    <a className={className} href={assets[asset] ?? siteConfig.latestRelease}>
      {children}
    </a>
  );
}
