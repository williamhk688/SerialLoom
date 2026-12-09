import { invoke, isTauri } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { mockApi } from "./mock";
import type {
  AppInfo,
  AppSettings,
  AutomationInfo,
  CreateHubRequest,
  DriverInfo,
  EndpointRequest,
  GpsSettings,
  HelperInfo,
  RfidActivity,
  RfidSettings,
  HubStatus,
  HubView,
  MonitorRecord,
  PortInfo,
  VirtualPortInfo,
} from "./types";

/** Typed wrapper over the Tauri commands in src-tauri/src/commands.rs. */
export interface Api {
  appInfo(): Promise<AppInfo>;
  getSettings(): Promise<AppSettings>;
  setSettings(settings: AppSettings): Promise<DriverInfo>;
  driverInfo(): Promise<DriverInfo>;
  listPorts(): Promise<PortInfo[]>;
  installDriver(): Promise<DriverInfo>;
  diagnostics(): Promise<string>;
  listVirtualPorts(): Promise<VirtualPortInfo[]>;
  createVirtualPorts(names: string[]): Promise<VirtualPortInfo[]>;
  renameVirtualPort(name: string, newName: string): Promise<VirtualPortInfo>;
  removeVirtualPort(name: string): Promise<void>;
  listHubs(): Promise<HubView[]>;
  createHub(request: CreateHubRequest): Promise<HubView>;
  startHub(id: string): Promise<HubView>;
  stopHub(id: string): Promise<HubView>;
  updateHub(id: string, name?: string, autostart?: boolean): Promise<HubView>;
  /** Changes a GPS simulator's settings; a running one takes them on at once. Index 0 is the master. */
  updateSimulator(id: string, index: number, gps: GpsSettings, cycleMs?: number): Promise<HubView>;
  /** Changes an RFID HID bridge's settings; a running one uses them on the next key. */
  updateRfid(id: string, index: number, rfid: RfidSettings): Promise<HubView>;
  /** Session log for one RFID bridge. Empty when the connection is stopped. */
  rfidActivity(id: string, index: number): Promise<RfidActivity>;
  rfidClearLog(id: string, index: number): Promise<void>;
  deleteHub(id: string, removeVirtualPorts: boolean): Promise<void>;
  addMember(id: string, request: EndpointRequest): Promise<HubView>;
  removeMember(id: string, index: number, removeVirtualPort: boolean): Promise<HubView>;
  hubMonitor(id: string, after: number): Promise<MonitorRecord[]>;
  onStatus(cb: (status: HubStatus[]) => void): Promise<UnlistenFn>;
  /** Another program changed ports or connections through the automation API. */
  onTopologyChanged(cb: () => void): Promise<UnlistenFn>;
  automationInfo(): Promise<AutomationInfo>;
  helperStatus(): Promise<HelperInfo>;
  installHelper(): Promise<HelperInfo>;
  removeHelper(): Promise<HelperInfo>;
  /** The notification-area menu's wording, in the app's language. */
  setTrayText(text: TrayText): Promise<void>;
}

/** `one` and `other` are templates with `{running}` and `{count}`. */
export interface TrayText {
  open: string;
  quit: string;
  starting: string;
  noHubs: string;
  one: string;
  other: string;
}

const tauriApi: Api = {
  appInfo: () => invoke("app_info"),
  getSettings: () => invoke("get_settings"),
  setSettings: (settings) => invoke("set_settings", { settings }),
  driverInfo: () => invoke("driver_info"),
  listPorts: () => invoke("list_ports"),
  installDriver: () => invoke("install_driver"),
  diagnostics: () => invoke("diagnostics"),
  listVirtualPorts: () => invoke("list_virtual_ports"),
  createVirtualPorts: (names) => invoke("create_virtual_ports", { names }),
  renameVirtualPort: (name, newName) => invoke("rename_virtual_port", { name, newName }),
  removeVirtualPort: (name) => invoke("remove_virtual_port", { name }),
  listHubs: () => invoke("list_hubs"),
  createHub: (request) => invoke("create_hub", { request }),
  startHub: (id) => invoke("start_hub", { id }),
  stopHub: (id) => invoke("stop_hub", { id }),
  updateHub: (id, name, autostart) => invoke("update_hub", { id, name, autostart }),
  updateSimulator: (id, index, gps, cycleMs) => invoke("update_simulator", { id, index, gps, cycleMs }),
  updateRfid: (id, index, rfid) => invoke("update_rfid", { id, index, rfid }),
  rfidActivity: (id, index) => invoke("rfid_activity", { id, index }),
  rfidClearLog: (id, index) => invoke("rfid_clear_log", { id, index }),
  deleteHub: (id, removeVirtualPorts) => invoke("delete_hub", { id, removeVirtualPorts }),
  addMember: (id, request) => invoke("add_member", { id, request }),
  removeMember: (id, index, removeVirtualPort) =>
    invoke("remove_member", { id, index, removeVirtualPort }),
  hubMonitor: (id, after) => invoke("hub_monitor", { id, after }),
  onStatus: (cb) => listen<HubStatus[]>("hub-status", (e) => cb(e.payload)),
  onTopologyChanged: (cb) => listen("topology-changed", () => cb()),
  automationInfo: () => invoke("automation_info"),
  helperStatus: () => invoke("helper_status"),
  installHelper: () => invoke("install_helper"),
  removeHelper: () => invoke("remove_helper"),
  setTrayText: (text) => invoke("set_tray_text", { text }),
};

/** True inside the desktop app; false in a plain browser (`npm run dev`). */
export const inTauri = isTauri();

/** In a plain browser the UI runs against an in-memory mock so it can be developed without Rust. */
export const api: Api = inTauri ? tauriApi : mockApi;

export async function openExternal(url: string) {
  if (!inTauri) {
    window.open(url, "_blank", "noopener");
    return;
  }
  const { openUrl } = await import("@tauri-apps/plugin-opener");
  await openUrl(url);
}

export function errorText(e: unknown): string {
  if (typeof e === "string") return e;
  if (e instanceof Error) return e.message;
  return JSON.stringify(e);
}
