import { invoke } from "@tauri-apps/api/core";
import type {
  AutostartState, DiagnosticEntry, InstanceInfo, OpenInstanceInput, OpenInstanceOutcome,
  RuntimeInfo, SettingsInfo,
} from "./types";

export const listRuntimes = () => invoke<RuntimeInfo[]>("list_runtimes");
export const listInstances = (includeHistory: boolean) =>
  invoke<InstanceInfo[]>("list_instances", { includeHistory });
export const openInstance = (input: OpenInstanceInput) =>
  invoke<OpenInstanceOutcome>("open_instance", { input });
export const stopInstance = (instanceId: string) => invoke<null>("stop_instance", { instanceId });
export const focusInstance = (instanceId: string) => invoke<null>("focus_instance", { instanceId });
export const getSettings = () => invoke<SettingsInfo>("get_settings");
export const saveSettings = (settings: SettingsInfo) => invoke<null>("save_settings", { settings });
export const autostartState = () => invoke<AutostartState>("autostart_state");
export const setAutostart = (enabled: boolean) => invoke<AutostartState>("set_autostart", { enabled });
export const recentDiagnostics = (limit: number) =>
  invoke<DiagnosticEntry[]>("recent_diagnostics", { limit });
