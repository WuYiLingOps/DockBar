import { Alignment, type Frame, type PhysicalMonitor } from "@dockbar/types";
import { invoke, subscribe } from "../../handlers/mod.ts";
import { DockBarCommand } from "../../handlers/commands.ts";
import { DockBarEvent } from "../../handlers/events.ts";

interface args {
  frame: Frame;
  originX?: Alignment | null;
  originY?: Alignment | null;
}

const monitors = {
  value: [] as PhysicalMonitor[],
};

export async function initMonitorsState(): Promise<void> {
  monitors.value = await invoke(DockBarCommand.SystemGetMonitors);
  subscribe(DockBarEvent.SystemMonitorsChanged, ({ payload }) => {
    monitors.value = payload;
  });
}

function monitorFromPoint(x: number, y: number): PhysicalMonitor | undefined {
  return monitors.value.find(
    (m) => m.rect.left <= x && x < m.rect.right && m.rect.top <= y && y < m.rect.bottom,
  );
}

function primaryMonitor(): PhysicalMonitor | undefined {
  return monitors.value.find((m) => m.isPrimary);
}

export function adjustPositionByPlacement({
  frame: { x, y, width, height },
  originX,
  originY,
}: args): Frame {
  if (originX === Alignment.Center) {
    x -= width / 2;
  } else if (originX === Alignment.End) {
    x -= width;
  }

  if (originY === Alignment.Center) {
    y -= height / 2;
  } else if (originY === Alignment.End) {
    y -= height;
  }

  const newFrame = fitIntoMonitor({ x, y, width, height });
  return {
    x: Math.round(newFrame.x),
    y: Math.round(newFrame.y),
    width: Math.round(newFrame.width),
    height: Math.round(newFrame.height),
  };
}

export function fitIntoMonitor({ x, y, width, height }: Frame): Frame {
  const monitor = monitorFromPoint(Math.round(x), Math.round(y)) || primaryMonitor();
  if (monitor) {
    // Clamp to the work area (excludes the taskbar) so popups/toolbars never end
    // up beneath system bars.
    const area = monitor.workRect;
    width = Math.min(width, area.right - area.left);
    height = Math.min(height, area.bottom - area.top);

    const x2 = x + width;
    const y2 = y + height;

    // check left edge
    if (x < area.left) {
      x = area.left;
    }

    // check top edge
    if (y < area.top) {
      y = area.top;
    }

    // check right edge
    if (x2 > area.right) {
      x = area.right - width;
    }

    // check bottom edge
    if (y2 > area.bottom) {
      y = area.bottom - height;
    }
  }

  return {
    x,
    y,
    width,
    height,
  };
}
