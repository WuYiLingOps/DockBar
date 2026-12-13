import { useMemo } from "preact/hooks";
import type { PhysicalMonitor } from "@dockbar/lib/types";
import { useTranslation } from "react-i18next";
import { Select } from "antd";

import { patchWegConfig } from "../../resources/Widget/dockbar/application.ts";
import { settings } from "../../../state/mod.ts";
import { monitors } from "../../../state/system.ts";

/**
 * "Show dock on" selector: picks which monitor the dock is shown on
 * (`null` = primary monitor). Persisted with the regular settings save
 * flow and applied through the widget manager reconcile.
 */
export function DockDisplayMonitorOption() {
  const { t } = useTranslation();
  const devices = monitors.value;
  const configured = settings.value.byWidget["@dockbar/dock"].defaultMonitor;

  const options = useMemo(
    () => [
      // Sentinel option: `null` defaultMonitor means "follow the primary monitor".
      { value: PRIMARY, label: t("dock.display_monitor.primary") },
      ...devices.map((device) => ({
        value: device.id,
        label: monitorLabel(device, t),
      })),
    ],
    [devices, t],
  );

  const configuredConnected = configured === null || devices.some((device) => device.id === configured);
  // When the configured monitor is disconnected the backend falls back to the
  // primary; surface that in the selector instead of showing a stale value.
  const value = configuredConnected ? (configured ?? PRIMARY) : FALLBACK;

  const fallbackOption = fallbackOptionOrNull(value, t);

  return (
    <Select
      value={value}
      options={fallbackOption ? [...options, fallbackOption] : options}
      onChange={(monitorId) => patchWegConfig({ defaultMonitor: monitorId === PRIMARY ? null : monitorId })}
      style={{ minWidth: 220 }}
    />
  );
}

const PRIMARY = "__primary__";
const FALLBACK = "__fallback__";

function monitorLabel(device: PhysicalMonitor, t: (key: string) => string): string {
  const name = device.name || device.id;
  // The plain sentinel option above already says "Primary monitor"; label the
  // primary device entry with its name so the two are distinguishable.
  return device.isPrimary ? `${name} (${t("dock.display_monitor.primary")})` : name;
}

function fallbackOptionOrNull(value: string, t: (key: string) => string) {
  if (value !== FALLBACK) {
    return null;
  }
  // Disabled entry reflecting the backend's primary fallback while the
  // configured monitor is disconnected; picking any real option rewrites it.
  return {
    value: FALLBACK,
    label: t("dock.default_monitor_fallback"),
    disabled: true,
  };
}
