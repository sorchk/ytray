export type RuntimeSource = "system" | "managed" | "custom";
export type BrowserKind = "chrome" | "chromeBeta" | "chromium" | "edge" | "chromeForTesting";
export type InstanceStatus = "running" | "stopped" | "failed";
export type AutostartState = "enabled" | "disabled" | "unavailable";

export interface RuntimeInfo {
  id: string;
  name: string;
  version: string;
  architecture: string;
  executablePath: string;
  source: RuntimeSource;
  kind: BrowserKind;
}

export interface InstanceInfo {
  id: string;
  name: string;
  runtimeID: string;
  runtimeName: string;
  runtimeVersion: string;
  runtimeKind: string;
  runtimeSource: string;
  mode: string;
  processID: number | null;
  debugPort: number;
  profilePath: string;
  startURL: string;
  startedAt: string | null;
  status: InstanceStatus;
  lastScreenshotPath: string | null;
  thumbnailPath: string | null;
  thumbnailUpdatedAt: string | null;
  lastPageTitle: string | null;
  lastPageURL: string | null;
  identityBadge: string;
  settingsSnapshot: unknown;
  pluginIDs: string[];
}

export interface OpenInstanceInput {
  instanceId?: string;
  url?: string;
  runtimeId?: string;
  useProxy: boolean;
}

export interface OpenInstanceOutcome {
  instance: InstanceInfo;
  launchStatus: string;
}

export interface ProxyPreset {
  id: string;
  server: string;
  remark: string;
  username: string;
  password: string;
  lastUsedAt: string;
}

/** 与 core 的 LaunchSettings 的 serde 形状一致（显式改名：defaultRuntimeID / homeURL / restrictWebRTC / defaultPluginIDs） */
export interface SettingsInfo {
  configurationVersion: number;
  defaultRuntimeID: string | null;
  profileRootPath: string;
  homeURL: string;
  proxyServer: string;
  proxyUsername: string;
  presetProxyServer: string;
  presetProxyScheme: "http" | "https";
  presetProxyHost: string;
  presetProxyPort: number;
  presetProxyUsername: string;
  presetProxyPassword: string;
  presetProxyRemark: string;
  presetProxyCheckTarget: string;
  recentProxyPresets: ProxyPreset[];
  debugPort: number;
  restrictWebRTC: boolean;
  disableNotifications: boolean;
  ignoreCertificateErrors: boolean;
  useTestType: boolean;
  colorizeBrowserInstances: boolean;
  autoConnectYakit: boolean;
  additionalFlags: string;
  defaultPluginIDs: string[];
  mcpAutoStart: boolean;
}

export interface DiagnosticEntry {
  timestamp: string;
  level: string;
  event: string;
  message: string;
}
