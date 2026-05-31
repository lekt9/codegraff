import type { ReactNode } from "react";

export type SettingsSection = "general" | "providers";

export interface AppSidebarControlProps {
  isFullscreen: boolean;
  isSidebarVisible: boolean;
  isSettingsViewOpen: boolean;
  onExitSettings: () => void;
  onToggleDesktopSidebar: () => void;
}

export interface SessionProviderProps {
  children: ReactNode;
}
