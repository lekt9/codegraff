import { create } from "zustand";

import { brandFaviconDataUri } from "./brandFavicon";

export type ThemeMode = "light" | "dark";
export type ThemePresetId = "warm-graphite" | "slate" | "nord" | "forest";

export const THEME_PRESET_IDS: ThemePresetId[] = [
  "warm-graphite",
  "slate",
  "nord",
  "forest",
];

const MODE_STORAGE_KEY = "codegraff:theme";
const PRESET_STORAGE_KEY = "codegraff:theme-preset";

function readStoredMode(): ThemeMode | null {
  try {
    const value = window.localStorage.getItem(MODE_STORAGE_KEY);
    return value === "light" || value === "dark" ? value : null;
  } catch {
    return null;
  }
}

function readStoredPreset(): ThemePresetId | null {
  try {
    const value = window.localStorage.getItem(PRESET_STORAGE_KEY);
    return THEME_PRESET_IDS.includes(value as ThemePresetId)
      ? (value as ThemePresetId)
      : null;
  } catch {
    return null;
  }
}

function readInitialMode(): ThemeMode {
  return readStoredMode() ?? "light";
}

function applyTheme(mode: ThemeMode, preset: ThemePresetId) {
  const root = document.documentElement;
  const isDark = mode === "dark";
  root.classList.toggle("dark", isDark);
  root.style.colorScheme = isDark ? "dark" : "light";
  root.dataset.theme = preset;
  updateFavicon(root);
}

// Repaint the favicon in the active theme's accent/background so it tracks the
// chosen preset and light/dark mode.
function updateFavicon(root: HTMLElement) {
  try {
    const styles = getComputedStyle(root);
    const accent = styles.getPropertyValue("--accent").trim() || "#e8a33d";
    const bg = styles.getPropertyValue("--background").trim() || "#16140f";
    const link = document.querySelector<HTMLLinkElement>('link[rel="icon"]');
    if (link != null) {
      link.type = "image/svg+xml";
      link.href = brandFaviconDataUri(accent, bg);
    }
  } catch {
    // Ignore if the document/styles are not ready yet.
  }
}

function persistMode(mode: ThemeMode) {
  try {
    window.localStorage.setItem(MODE_STORAGE_KEY, mode);
  } catch {
    // Ignore storage failures; the in-memory theme still updates.
  }
}

function persistPreset(preset: ThemePresetId) {
  try {
    window.localStorage.setItem(PRESET_STORAGE_KEY, preset);
  } catch {
    // Ignore storage failures; the in-memory theme still updates.
  }
}

const initialMode = readInitialMode();
const initialPreset = readStoredPreset() ?? "warm-graphite";

// Apply immediately at module import (before React renders) to avoid a flash.
applyTheme(initialMode, initialPreset);

type ThemeStore = {
  mode: ThemeMode;
  preset: ThemePresetId;
  setMode: (mode: ThemeMode) => void;
  toggleMode: () => void;
  setPreset: (preset: ThemePresetId) => void;
};

export const useThemeStore = create<ThemeStore>((set, get) => ({
  mode: initialMode,
  preset: initialPreset,
  setMode: (mode) => {
    persistMode(mode);
    applyTheme(mode, get().preset);
    set({ mode });
  },
  toggleMode: () => {
    const mode = get().mode === "dark" ? "light" : "dark";
    persistMode(mode);
    applyTheme(mode, get().preset);
    set({ mode });
  },
  setPreset: (preset) => {
    persistPreset(preset);
    applyTheme(get().mode, preset);
    set({ preset });
  },
}));
