import type { EntityState } from "glass-ux/entity";

import type { CastDeviceFieldsFragment } from "@/graphql/generated/graphql";
import { formatRelative, parseTimestamp } from "@/lib/format";

export type CastDevice = CastDeviceFieldsFragment;

export interface DlnaServiceEndpoint {
  serviceType: string;
  controlUrl: string;
  scpdUrl?: string;
}

export interface DlnaDiscoveryEndpoints {
  urlBase?: string;
  avTransport?: DlnaServiceEndpoint;
  renderingControl?: DlnaServiceEndpoint;
  connectionManager?: DlnaServiceEndpoint;
  sinkProtocols?: string[];
  scopeError?: string;
}

/** What discovery learned about a receiver (`CastDevice.discoveryDetails`, written by the server's `cast::describe`). */
export interface CastDiscoveryDetails {
  protocol?: "googleCast" | "dlna";
  reportedName?: string;
  modelDescription?: string;
  modelNumber?: string;
  serviceName?: string;
  hostname?: string;
  addresses?: string[];
  capabilities?: string[];
  runningApp?: string;
  txt?: Record<string, string>;
  descriptionUrl?: string;
  server?: string;
  usn?: string;
  services?: string[];
  descriptionError?: string;
  dlna?: DlnaDiscoveryEndpoints;
}

export interface CastDeviceCapabilities {
  canPlay: boolean;
  canVolume: boolean;
  canMute: boolean;
  audioOnly: boolean;
  blocker?: string;
  volumeBlocker?: string;
}

export function discoveryDetails(device: Pick<CastDevice, "discoveryDetails">): CastDiscoveryDetails {
  if (!device.discoveryDetails) return {};
  try {
    const value: unknown = JSON.parse(device.discoveryDetails);
    return value && typeof value === "object" ? (value as CastDiscoveryDetails) : {};
  } catch {
    return {};
  }
}

/**
 * The name the receiver reports, tidied as discovery tidies it (Samsung's "[TV] " prefix
 * dropped), or nothing when it reported none.
 */
export function reportedDisplayName(device: Pick<CastDevice, "discoveryDetails">): string | undefined {
  const name = discoveryDetails(device).reportedName?.trim();
  if (!name) return undefined;
  const tagged = /^\[([^\]]{1,6})\]\s*(.+)$/.exec(name);
  return tagged ? tagged[2]!.trim() : name;
}

export type CastProtocol ="googleCast" | "dlna" | "unknown";

export function castProtocol(device: Pick<CastDevice, "deviceType">): CastProtocol {
  const type = device.deviceType.trim().toUpperCase();
  if (type === "CHROMECAST" || type === "CHROMECAST_AUDIO") return "googleCast";
  if (type === "DLNA_RENDERER") return "dlna";
  return "unknown";
}

export const PROTOCOL_LABEL: Record<CastProtocol, string> = { googleCast: "Google Cast", dlna: "DLNA", unknown: "Unknown" };

/** True when a DLNA renderer explicitly advertised only HTTP audio formats. */
function dlnaIsAudioOnly(details: CastDiscoveryDetails): boolean {
  const sinks = details.dlna?.sinkProtocols;
  if (!sinks?.length) return false;
  let hasAudio = false;
  for (const entry of sinks) {
    const parts = entry.split(":");
    const proto = (parts[0] ?? "").trim().toLowerCase();
    const format = (parts[2] ?? "").split(";")[0]?.trim().toLowerCase() ?? "";
    if (proto !== "http-get" && proto !== "*") continue;
    if (format === "*" || format === "*/*" || format.startsWith("video/")) return false;
    if (format.startsWith("audio/")) hasAudio = true;
  }
  return hasAudio;
}

/** Capability checks derived from the receiver's persisted protocol and UPnP details. */
export function castDeviceCapabilities(
  device: Pick<CastDevice, "deviceType" | "enabled" | "playbackSupported" | "discoveryDetails">,
): CastDeviceCapabilities {
  const protocol = castProtocol(device);
  const details = discoveryDetails(device);
  const audioOnly =
    device.deviceType.trim().toUpperCase() === "CHROMECAST_AUDIO" ||
    (protocol === "dlna" && dlnaIsAudioOnly(details));

  if (device.enabled === false) {
    return {
      canPlay: false,
      canVolume: false,
      canMute: false,
      audioOnly,
      blocker: "Turned off in Settings › Casting.",
    };
  }

  if (protocol === "googleCast") {
    if (device.playbackSupported !== true) {
      return {
        canPlay: false,
        canVolume: false,
        canMute: false,
        audioOnly,
        blocker: "This Google Cast receiver is not ready for playback.",
      };
    }
    return { canPlay: true, canVolume: true, canMute: true, audioOnly };
  }

  if (protocol === "dlna") {
    if (details.descriptionError) {
      return {
        canPlay: false,
        canVolume: false,
        canMute: false,
        audioOnly,
        blocker: `Could not read this DLNA renderer's description (${details.descriptionError}). Run discovery again when it is on.`,
      };
    }
    if (details.dlna?.scopeError) {
      return {
        canPlay: false,
        canVolume: false,
        canMute: false,
        audioOnly,
        blocker: "This DLNA renderer's service URLs point outside its own address and cannot be used.",
      };
    }
    const hasAvTransport = Boolean(details.dlna?.avTransport) || (device.playbackSupported === true && !details.dlna);
    if (!hasAvTransport || device.playbackSupported !== true) {
      const blocker = details.services?.length
        ? "This DLNA device does not advertise an AVTransport playback service."
        : "DLNA playback services have not been verified yet. Run discovery again to inspect this renderer.";
      return {
        canPlay: false,
        canVolume: false,
        canMute: false,
        audioOnly,
        blocker,
      };
    }
    const hasRenderingControl =
      Boolean(details.dlna?.renderingControl) ||
      (!details.dlna && Boolean(details.services?.some((service) => service.toLowerCase().startsWith("renderingcontrol"))));
    return {
      canPlay: true,
      canVolume: hasRenderingControl,
      canMute: hasRenderingControl,
      audioOnly,
      volumeBlocker: hasRenderingControl
        ? undefined
        : "This DLNA renderer does not advertise RenderingControl for volume and mute.",
    };
  }

  return {
    canPlay: false,
    canVolume: false,
    canMute: false,
    audioOnly,
    blocker: "This receiver's protocol is not supported for playback.",
  };
}

/** "Google Cast", "Google Cast · audio only", "DLNA", "DLNA · audio only". */
export function protocolLabel(device: Pick<CastDevice, "deviceType" | "discoveryDetails">): string {
  const protocol = castProtocol(device);
  const audio =
    device.deviceType.trim().toUpperCase() === "CHROMECAST_AUDIO" ||
    (protocol === "dlna" && dlnaIsAudioOnly(discoveryDetails(device)));
  if (audio && protocol === "googleCast") return "Google Cast · audio only";
  if (audio && protocol === "dlna") return "DLNA · audio only";
  return PROTOCOL_LABEL[protocol];
}

/** How the row came to exist. */
export function originLabel(device: Pick<CastDevice, "isManual" | "discoveryOrigin" | "deviceType">): string {
  if (device.isManual && device.discoveryOrigin !== "NETWORK") return "Added by address";
  const protocol = castProtocol(device);
  if (protocol === "googleCast") return "Found on the network (mDNS)";
  if (protocol === "dlna") return "Found on the network (SSDP)";
  return "Found on the network";
}

/** Why Librarian can't send media to it, or nothing when it can. */
export function playbackBlocker(device: CastDevice): string | undefined {
  return castDeviceCapabilities(device).blocker;
}

/** "Samsung Electronics UA55KS8000", or the model alone. */
export function makeAndModel(device: Pick<CastDevice, "manufacturer" | "model">): string {
  const maker = device.manufacturer?.trim();
  const model = device.model?.trim();
  if (maker && model) return model.toLowerCase().startsWith(maker.split(" ")[0]!.toLowerCase()) ? model : `${maker} ${model}`;
  return maker || model || "";
}

/** Answered discovery in the last quarter of an hour. */
const AVAILABLE_MS = 15 * 60_000;

export function castDeviceState(device: CastDevice, now = Date.now()): EntityState {
  if (device.enabled === false) return { id: "disabled", label: "Turned off", tone: "neutral", paused: true };
  if (device.lastProbeError) return { id: "error", label: "Not responding", tone: "danger" };
  const seen = parseTimestamp(device.lastSeenAt)?.getTime();
  if (seen === undefined) return { id: "manual", label: device.isManual ? "Added by address" : "Not seen yet", tone: "neutral" };
  if (now - seen < AVAILABLE_MS) return { id: "available", label: "Available", tone: "success" };
  return { id: "away", label: `Seen ${formatRelative(device.lastSeenAt, now)}`, tone: "neutral" };
}

/** A TV, a speaker, or a cast dongle, for its glyph. */
export function castDeviceForm(device: CastDevice): "tv" | "speaker" | "cast" {
  if (device.deviceType.trim().toUpperCase() === "CHROMECAST_AUDIO") return "speaker";
  const details = discoveryDetails(device);
  if (castProtocol(device) === "dlna" && dlnaIsAudioOnly(details)) return "speaker";
  const said = [device.model, details.reportedName, details.modelDescription].filter(Boolean).join(" ").toLowerCase();
  if (/\btv\b|television|\[tv\]|bravia|tizen|webos|roku|shield|fire ?tv/.test(said)) return "tv";
  if (castProtocol(device) === "dlna") return /speaker|audio|sonos|receiver|\[av\]/.test(said) ? "speaker" : "tv";
  return "cast";
}
