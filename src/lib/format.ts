import { t } from "../i18n";
import { withRfidDefaults, type EndpointRequest, type EndpointSpec, type EndpointStatus, type HubEndpoint, type HubKind, type SerialSettings } from "./types";

export function formatBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  if (n < 1024 ** 3) return `${(n / 1024 / 1024).toFixed(1)} MB`;
  return `${(n / 1024 ** 3).toFixed(2)} GB`;
}

export function formatRate(bps: number): string {
  if (bps < 1) return "0 B/s";
  return `${formatBytes(Math.round(bps))}/s`;
}

export function serialSummary(s: SerialSettings): string {
  const p = s.parity === "none" ? "N" : s.parity === "odd" ? "O" : "E";
  return `${s.baudRate} ${s.dataBits}${p}${s.stopBits === "one" ? 1 : 2}`;
}

export function endpointTitle(e: HubEndpoint): string {
  return specTitle(e.spec);
}

export function specTitle(s: EndpointSpec | EndpointRequest): string {
  switch (s.kind) {
    case "serial":
    case "virtual":
      return s.port;
    case "tcpServer":
      return `:${s.bind.split(":").pop()}`;
    case "tcpClient":
      return s.address;
    case "udp":
      return s.settings.receive ? s.settings.bind : s.settings.destination;
    case "replay":
      return s.settings.path.split(/[\\/]/).pop() || t(`editor.${s.settings.format}`);
    case "newVirtual":
      return s.name === "COM#" ? t("endpoint.autoCom") : s.name;
  }
}

/**
 * When a hub's ports run at different speeds, lists them (e.g. "COM20 9600, COM21 115200").
 * Real ports use their configured speed; virtual ports the speed their program chose.
 */
export function speedMismatch(endpoints: HubEndpoint[], statuses: EndpointStatus[]): string | null {
  const speeds = endpoints.flatMap((e, i) => {
    if (e.spec.kind === "serial") return [{ port: e.spec.port, baud: e.spec.settings.baudRate }];
    const line = statuses[i]?.line;
    if (e.spec.kind === "virtual" && line) return [{ port: e.spec.port, baud: line.baudRate }];
    return [];
  });
  if (new Set(speeds.map((s) => s.baud)).size < 2) return null;
  return speeds.map((s) => `${s.port} ${s.baud}`).join(", ");
}

export function endpointSubtitle(e: HubEndpoint, running: boolean, status?: EndpointStatus): string {
  const s = e.spec;
  switch (s.kind) {
    case "serial":
      return serialSummary(s.settings);
    case "virtual":
      if (!status?.peerOpen) return t("endpoint.waiting");
      return status.line
        ? t("endpoint.app", { baud: status.line.baudRate, framing: status.line.framing })
        : t("endpoint.appConnected");
    case "tcpServer":
      return running ? t("endpoint.listen", { bind: s.bind }) : `${t("common.stopped")} · ${s.bind}`;
    case "tcpClient":
      return t("endpoint.tcpClient");
    case "udp":
      return s.settings.destination ? `UDP → ${s.settings.destination}` : "UDP";
    case "replay":
      if (s.settings.format === "rfidHid") {
        const rfid = withRfidDefaults(s.settings.rfid);
        return `${rfid.prefixHex || "—"} … ${rfid.suffixHex || "—"}`;
      }
      return t(`editor.${s.settings.format}`);
  }
}

export const HUB_KINDS: HubKind[] = ["split", "join", "bridge", "bus"];

export const HUB_COLOR: Record<HubKind, string> = {
  split: "#22d3ee",
  join: "#a78bfa",
  bridge: "#34d399",
  bus: "#fbbf24",
};

/** The connection type's name, e.g. "Split". */
export function hubLabel(kind: HubKind): string {
  return t(`hub.${kind}.label`);
}

/** One sentence on what the connection type does. */
export function hubDescription(kind: HubKind): string {
  return t(`hub.${kind}.describe`);
}

export function hex(bytes: number[], prefixed = false): string {
  return bytes.map((byte) => {
    const value = byte.toString(16).padStart(2, "0");
    return prefixed ? `0x${value.toUpperCase()}` : value;
  }).join(" ");
}

export function ascii(bytes: number[]): string {
  return bytes
    .map((b) => (b === 13 ? "␍" : b === 10 ? "␊" : b >= 32 && b < 127 ? String.fromCharCode(b) : "·"))
    .join("");
}
