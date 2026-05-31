// Shared codegraff brand mark — a minimal connected node-graph (a "graff").
// Used by the dynamic favicon (themeStore), the static favicon file, the app
// icon, and the landing BrandMark so they stay in sync.

const EDGE_PATH = "M160 348 300 250 360 140";
const NODES = [
  { cx: 160, cy: 348, r: 42 },
  { cx: 300, cy: 250, r: 46 },
  { cx: 360, cy: 140, r: 42 },
] as const;

export function brandSvgMarkup({
  accent,
  bg,
  tile,
}: {
  accent: string;
  bg: string;
  tile: boolean;
}): string {
  const tileRect = tile
    ? `<rect width="512" height="512" rx="116" fill="${bg}"/>`
    : "";
  const circles = NODES.map(
    (n) => `<circle cx="${n.cx}" cy="${n.cy}" r="${n.r}" fill="${accent}"/>`,
  ).join("");
  return `<svg xmlns="http://www.w3.org/2000/svg" width="512" height="512" viewBox="0 0 512 512" role="img" aria-label="Codegraff">${tileRect}<path d="${EDGE_PATH}" fill="none" stroke="${accent}" stroke-width="26" stroke-linecap="round" stroke-linejoin="round"/>${circles}</svg>`;
}

export function brandFaviconDataUri(accent: string, bg: string): string {
  const svg = brandSvgMarkup({ accent, bg, tile: true });
  return `data:image/svg+xml,${encodeURIComponent(svg)}`;
}
