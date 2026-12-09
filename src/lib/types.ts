// Mirrors crates/serialloom-core/src/model.rs and config.rs.

export type Parity = "none" | "odd" | "even";
export type StopBits = "one" | "two";
export type FlowControl = "none" | "software" | "hardware";

export interface SerialSettings {
  baudRate: number;
  dataBits: number;
  parity: Parity;
  stopBits: StopBits;
  flowControl: FlowControl;
}

export const FILE_FORMATS = ["file", "nmea0183", "nmea2000"] as const;
export const SOURCE_FORMATS = ["file", "gps0183", "gps2000", "rfidHid"] as const;
export const REPLAY_FORMATS = [...FILE_FORMATS, "gps0183", "gps2000", "rfidHid"] as const;
export type SourceFormat = typeof SOURCE_FORMATS[number];
export const isGps = (format: ReplayFormat) => format === "gps0183" || format === "gps2000";
export const isRfid = (format: ReplayFormat) => format === "rfidHid";

/** NMEA 0183 sentences the GPS simulator can send, in the order it sends them. */
export const NMEA_SENTENCES = ["RMC", "GGA", "GLL", "GSA", "GSV", "VTG", "ZDA", "HDT"] as const;
export type NmeaSentence = typeof NMEA_SENTENCES[number];
export const GPS_FIXES = ["gps", "dgps", "rtk", "float", "estimated", "none"] as const;
export type GpsFix = typeof GPS_FIXES[number];

/** A GPS simulator's settings; numbers are text, as typed, and checked by SerialLoom. */
export interface GpsSettings {
  latitude: string;
  longitude: string;
  /** True course, degrees. */
  course: string;
  /** Knots. */
  speed: string;
  motion: "fixed" | "moving";
  /** Metres above mean sea level. */
  altitude: string;
  fix: GpsFix;
  satellites: string;
  hdop: string;
  vdop: string;
  pdop: string;
  /** Magnetic variation, degrees, east positive; empty when unknown. */
  variation: string;
  /** Random position error, metres. */
  noise: string;
  talker: "GP" | "GN";
  sentences: NmeaSentence[];
}

export const DEFAULT_GPS: GpsSettings = {
  latitude: "48.8584", longitude: "2.2945", course: "90", speed: "5", motion: "moving",
  altitude: "35", fix: "gps", satellites: "8", hdop: "1.0", vdop: "1.5", pdop: "1.8",
  variation: "", noise: "0", talker: "GP", sentences: ["RMC", "GGA", "VTG"],
};

/** Fills in fields that settings saved before they existed do not have. */
export const withGpsDefaults = (gps?: Partial<GpsSettings>): GpsSettings => ({ ...DEFAULT_GPS, ...gps });

/** RFID HID bridge settings, as typed. Defaults match the eClass bridge. */
export interface RfidSettings {
  prefixHex: string;
  suffixHex: string;
  /** Whole number; 0 means any length. */
  cardLength: string;
  onlyDigits: boolean;
  /** Seconds. A longer gap silently clears the buffer. */
  maxKeyInterval: string;
  /** Seconds. A second card inside this window is ignored. */
  cooldown: string;
}

export const DEFAULT_RFID: RfidSettings = {
  prefixHex: "02", suffixHex: "03", cardLength: "10", onlyDigits: true,
  maxKeyInterval: "0.05", cooldown: "0.8",
};

export const withRfidDefaults = (rfid?: Partial<RfidSettings>): RfidSettings => ({ ...DEFAULT_RFID, ...rfid });

export type RfidIssue = "prefix" | "suffix" | "length" | "interval" | "cooldown";

/** Same checks as the engine: hex like Python's `bytes.fromhex`, then int / float. */
export function rfidIssue(settings: RfidSettings): RfidIssue | null {
  if (parseHex(settings.prefixHex) === null) return "prefix";
  if (parseHex(settings.suffixHex) === null) return "suffix";
  if (parseCardLength(settings.cardLength) === null) return "length";
  if (parseFloatText(settings.maxKeyInterval, false) === null) return "interval";
  if (parseFloatText(settings.cooldown, true) === null) return "cooldown";
  return null;
}

function parseHex(text: string): number[] | null {
  const stripped = text.replace(/[ \t\n\r\f\v]/g, "");
  if (stripped.length % 2 !== 0 || /[^0-9a-fA-F]/.test(stripped)) return null;
  const out: number[] = [];
  for (let i = 0; i < stripped.length; i += 2) out.push(Number.parseInt(stripped.slice(i, i + 2), 16));
  return out;
}

function parseCardLength(text: string): number | null {
  const trimmed = text.trim();
  if (!/^[+]?\d+$/.test(trimmed)) return null;
  const value = Number(trimmed);
  return Number.isSafeInteger(value) && value >= 0 ? value : null;
}

function parseFloatText(text: string, allowZero: boolean): number | null {
  const trimmed = text.trim();
  if (!/^[+]?(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?$/i.test(trimmed)) return null;
  const value = Number(trimmed);
  if (!Number.isFinite(value) || value < 0 || (!allowZero && value === 0)) return null;
  return value;
}

/**
 * Hex of prefix + an example card + suffix. The example is `0123456789`
 * repeated to the card length (10 when length is 0). Lengths above 64 are
 * not expanded: the preview is prefix and suffix only.
 */
export function rfidPreview(settings: RfidSettings): { hex: string; card: string } | null {
  if (rfidIssue(settings)) return null;
  const prefix = parseHex(settings.prefixHex) ?? [];
  const suffix = parseHex(settings.suffixHex) ?? [];
  const length = parseCardLength(settings.cardLength) ?? 0;
  const n = length === 0 ? 10 : length;
  const card = n > 64 ? "" : Array.from({ length: n }, (_, i) => String(i % 10)).join("");
  const bytes = [...prefix, ...[...card].map((ch) => ch.charCodeAt(0)), ...suffix];
  return { hex: bytes.map((b) => b.toString(16).padStart(2, "0")).join(" "), card };
}

/** One line of the RFID session log, mirrored from `serialloom_core::rfid`. */
export type RfidLogLine =
  | { kind: "sent"; timeMs: number; card: string; hex: string }
  | { kind: "rejected"; timeMs: number; card: string; reason: string; length: number; expected: number }
  | { kind: "ignored"; timeMs: number; card: string }
  | { kind: "info"; timeMs: number; message: string; detail?: string };

export interface RfidActivity {
  listening: boolean;
  /** `"stopped"`, `"listening"`, or `"reconnecting"`. */
  phase?: string;
  forwarded: number;
  lines: RfidLogLine[];
}

export type ReplayFormat = typeof REPLAY_FORMATS[number];

export interface ReplaySettings {
  path: string;
  format: ReplayFormat;
  gps?: GpsSettings;
  rfid?: RfidSettings;
  repeat: boolean;
  timestamped: boolean;
  bytesPerSecond: number;
  cycleMs: number;
  linesPerCycle: number;
}

export interface UdpSettings {
  bind: string;
  destination: string;
  receive: boolean;
  framing: "raw" | "nmea0183";
}

export type EndpointSpec =
  | { kind: "serial"; port: string; settings: SerialSettings }
  | { kind: "virtual"; port: string }
  | { kind: "tcpServer"; bind: string }
  | { kind: "tcpClient"; address: string }
  | { kind: "udp"; settings: UdpSettings }
  | { kind: "replay"; settings: ReplaySettings };

export type EndpointRequest = EndpointSpec | { kind: "newVirtual"; name: string };

export interface HubEndpoint {
  spec: EndpointSpec;
  /** True when the hub created this virtual port. */
  created: boolean;
}

export type HubKind = "split" | "join" | "bridge" | "bus";

export interface HubSpec {
  id: string;
  name: string;
  kind: HubKind;
  master: HubEndpoint;
  members: HubEndpoint[];
  autostart: boolean;
}

export interface EndpointStatus {
  rxBytes: number;
  txBytes: number;
  droppedBytes: number;
  connected: boolean;
  /** Virtual ports: a program has the COM side open. */
  peerOpen: boolean;
  lastError: string | null;
  /** Data for this endpoint is being dropped right now (e.g. its program is not reading). Clears once data flows again. */
  warning?: string | null;
  /** Virtual ports: the line settings the program chose (null while no program has the port open). */
  line?: LineStatus | null;
}

export interface LineStatus {
  baudRate: number;
  /** Data bits, parity, stop bits, e.g. "8N1". */
  framing: string;
  dtr: boolean;
  rts: boolean;
}

export interface HubStatus {
  id: string;
  running: boolean;
  endpoints: EndpointStatus[];
}

export interface HubView {
  spec: HubSpec;
  status: HubStatus;
}

export interface CreateHubRequest {
  name: string;
  kind: HubKind;
  master: EndpointRequest;
  members: EndpointRequest[];
  autostart: boolean;
  start: boolean;
}

export interface MonitorRecord {
  seq: number;
  timestampMs: number;
  source: number;
  data: number[];
}

export type PortKind = "usb" | "pci" | "bluetooth" | "virtual" | "unknown";

export interface PortInfo {
  name: string;
  kind: PortKind;
  description: string | null;
  manufacturer: string | null;
  vid: number | null;
  pid: number | null;
  serialNumber: string | null;
  inUseBy: string | null;
  present: boolean;
}

export interface DriverInfo {
  id: string;
  name: string;
  available: boolean;
  installable: boolean;
  location: string | null;
  message: string | null;
}

export type VirtualPortState = "ready" | "problem" | "stopped";

export interface VirtualPortInfo {
  id: string;
  name: string;
  state: VirtualPortState;
  problem: string | null;
  problemCode: number | null;
  problemStatus: string | null;
  /** What the driver recorded while starting. */
  driverReport: string | null;
}

export type DriverKind = "usb" | "native" | "demo";

export interface AppSettings {
  driver: DriverKind;
  /** Lets other programs of this Windows user control SerialLoom (serialloom-cli, test scripts). */
  automation: boolean;
  /** Start SerialLoom in the background when the user signs in to Windows. */
  startWithWindows: boolean;
}

/** SerialLoom Helper: the service that makes port changes without a UAC prompt each time. */
export interface HelperInfo {
  supported: boolean;
  installed: boolean;
  running: boolean;
}

export interface AutomationInfo {
  running: boolean;
  pipe: string | null;
  error: string | null;
  /** Full path of serialloom-cli.exe, when installed. */
  cliPath: string | null;
}

export interface AppInfo {
  name: string;
  version: string;
  repository: string;
  platform: string;
}

export const DEFAULT_SERIAL: SerialSettings = {
  baudRate: 115200,
  dataBits: 8,
  parity: "none",
  stopBits: "one",
  flowControl: "none",
};
