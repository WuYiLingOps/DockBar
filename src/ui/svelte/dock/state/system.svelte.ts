import { DockBarSide } from "@dockbar/lib/types";
import { currentMonitorId, monitors, mousePos } from "./getters.svelte.ts";

const _currentMonitor = $derived.by(() => {
  const monitor = monitors.value.find((m) => m.id === currentMonitorId);
  if (!monitor) {
    throw new Error("Current monitor not found");
  }
  return monitor;
});

const THRESHOLD = 2;
function inRange(value: number, origin: number) {
  return value >= origin - THRESHOLD && value <= origin + THRESHOLD;
}

const _mouseAtEdge = $derived.by((): DockBarSide | null => {
  // Edge detection uses the work area (excludes the taskbar) so that waking the
  // dock matches where it actually docks, not the physical screen edge hidden
  // behind system bars.
  const box = _currentMonitor.workRect;
  const x = mousePos.value.x;
  const y = mousePos.value.y;

  const isOutHorizontally = x < box.left || x > box.right;
  if (!isOutHorizontally) {
    if (inRange(y, box.top)) return DockBarSide.Top;
    if (inRange(y, box.bottom - 1)) return DockBarSide.Bottom;
  }

  const isOutVertically = y < box.top || y > box.bottom;
  if (!isOutVertically) {
    if (inRange(x, box.left)) return DockBarSide.Left;
    if (inRange(x, box.right - 1)) return DockBarSide.Right;
  }

  return null;
});

class SystemState {
  get currentMonitor() {
    return _currentMonitor;
  }

  get mouseAtEdge(): DockBarSide | null {
    return _mouseAtEdge;
  }
}

export const systemState = new SystemState();
