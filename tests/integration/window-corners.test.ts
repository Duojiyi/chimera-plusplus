import { describe, expect, it } from "vitest";
import fs from "node:fs";
import path from "node:path";

const read = (file: string) =>
  fs.readFileSync(path.resolve(__dirname, "../..", file), "utf8");
const globalCss = read("src/index.css");
const shellCss = read("src/chimera.css");
const native = read("src-tauri/src/lib.rs");
const windowFit = read("src-tauri/src/window_fit.rs");
const config = JSON.parse(read("src-tauri/tauri.conf.json"));

describe("window corner clipping", () => {
  it("clips both portal and application surfaces to the same window radius", () => {
    expect(globalCss).toContain("--window-radius: 8px;");
    for (const selector of ["body", "#root"]) {
      const block = [
        ...globalCss.matchAll(
          new RegExp(`(?:^|\\n)${selector} \\{([^}]+)\\}`, "g"),
        ),
      ]
        .map((match) => match[1])
        .join("\n");
      expect(block).toContain("border-radius: var(--window-radius);");
      expect(block).toContain(
        "clip-path: inset(0 round var(--window-radius));",
      );
      expect(block).toMatch(/background(?:-color)?: transparent;/);
    }
    expect(shellCss).toContain("--r-xl: var(--window-radius, 16px);");
    expect(shellCss).toContain("clip-path: inset(0 round var(--r-xl));");
  });

  it("keeps the native region aligned to the viewport at any display scale", () => {
    const start = windowFit.indexOf("let scale_factor = window.scale_factor()");
    const end = windowFit.indexOf("// SetWindowRgn owns");
    expect(start).toBeGreaterThanOrEqual(0);
    expect(end).toBeGreaterThan(start);
    const region = windowFit.slice(start, end);
    expect(region).toContain("32.0 * scale_factor");
    expect(region).toMatch(
      /CreateRoundRectRgn\(\s*0,\s*0,\s*size.width as i32,\s*size.height as i32,/,
    );
    expect(region).not.toContain("saturating_add(1)");
    expect(native).toContain("apply_windows_rounded_corners");
    expect(native).toContain("tauri::WindowEvent::ScaleFactorChanged");
  });

  it("keeps the native window transparent and free of rectangular decorations", () => {
    expect(
      config.app.windows.find(
        (window: { label: string }) => window.label === "main",
      ),
    ).toMatchObject({
      transparent: true,
      decorations: false,
      shadow: false,
    });
  });
});
