/** Layout regression checks for the connected provider table and shared shell. */
import { describe, expect, it } from "vitest";
import fs from "node:fs";
import path from "node:path";

const CSS_PATH = path.resolve(__dirname, "../../src/chimera.css");
const css = fs.readFileSync(CSS_PATH, "utf8");
const tableCss = fs.readFileSync(
  path.resolve(__dirname, "../../src/components/ProviderLineTable.css"),
  "utf8",
);

// ---------------------------------------------------------------------------
// Helper: extract the text of the FIRST CSS block whose selector matches
// ---------------------------------------------------------------------------
function extractBlock(selector: string, source = css): string {
  // Escape selector for regex use
  const escaped = selector.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const re = new RegExp(`${escaped}\\s*\\{([^}]*)\\}`, "s");
  const match = re.exec(source);
  return match ? match[1] : "";
}

describe("provider table scrolling and fixed row geometry", () => {
  it("exposes a thin native scrollbar for long lists", () => {
    const block = extractBlock(".provider-page", tableCss);
    expect(block).toContain("overflow: auto");
    expect(block).toContain("scrollbar-width: thin");
  });
  it("allows the scroll container to fit its parent", () => {
    expect(extractBlock(".provider-page", tableCss)).toContain("min-height: 0");
  });
  it("overrides the global WebKit scrollbar hiding rule", () => {
    const block = extractBlock(".provider-page::-webkit-scrollbar", tableCss);
    expect(block).toContain("display: block");
    expect(block).toContain("width: 6px");
    expect(block).toContain("height: 6px");
  });
  it("keeps two-line ledger rows flexible and reserves space for actions", () => {
    // Content can grow in comfortable reading mode.
    const block = extractBlock(".provider-table-row", tableCss);
    expect(block).toContain("min-height: 54px");
    expect(block).toContain("108px 136px");
    expect(block).toContain("gap: 14px");
  });
  it("keeps long cell content inside its column", () => {
    const block = extractBlock(".provider-table-row > *", tableCss);
    expect(block).toContain("min-width: 0");
    expect(block).toContain("text-overflow: ellipsis");
  });
});

describe("chimera.css — Bug 2 update banner styles", () => {
  it(".route-update-banner block exists", () => {
    expect(css).toContain(".route-update-banner");
  });

  it(".route-update-banner-copy block exists", () => {
    expect(css).toContain(".route-update-banner-copy");
  });

  it("uses the Chimera brand color token for the update indicator", () => {
    const block = extractBlock(".route-update-banner > i");
    expect(block).toContain("background: var(--ch-accent)");
    expect(block).not.toContain("var(--accent");
  });

  it(".route-update-banner-actions block exists", () => {
    expect(css).toContain(".route-update-banner-actions");
  });

  it(".route-update-banner-actions button.primary block exists", () => {
    expect(css).toContain("button.primary");
  });

  it("uses the Chimera brand color token for the update action default state", () => {
    const block = extractBlock(".route-update-banner-actions button.primary");
    expect(block).toContain("background: var(--ch-accent)");
    expect(block).not.toContain("var(--accent");
  });
});

describe("DeepLinkImportDialog.css — MCP server rows column cap and mobile collapse (R1B-15)", () => {
  const dlCss = fs.readFileSync(
    path.resolve(__dirname, "../../src/components/DeepLinkImportDialog.css"),
    "utf8",
  );

  it("caps column 1 width and wraps long MCP field keys without crushing values", () => {
    const rowsBlock = extractBlock(".dl-server-rows", dlCss);
    expect(rowsBlock).toContain(
      "grid-template-columns: minmax(72px, min(180px, 38%)) minmax(0, 1fr)",
    );
    const dtBlock = extractBlock(".dl-server-rows dt", dlCss);
    expect(dtBlock).toContain("min-width: 0");
    expect(dtBlock).toContain("overflow-wrap: anywhere");
  });

  it("collapses .dl-server-rows to a single column inside @media (max-width: 640px)", () => {
    const mediaStart = dlCss.indexOf("@media (max-width: 640px)");
    expect(mediaStart).toBeGreaterThan(-1);
    const mediaSlice = dlCss.slice(mediaStart);
    expect(mediaSlice).toContain(".dl-server-rows");
    expect(mediaSlice).toContain("grid-template-columns: minmax(0, 1fr)");
  });
});

describe("FullScreenPanel & ProviderEditorPage CSS loading and cascade (R2B-01 / R2B-02)", () => {
  const panelTsx = fs.readFileSync(
    path.resolve(__dirname, "../../src/components/common/FullScreenPanel.tsx"),
    "utf8",
  );
  const panelCss = fs.readFileSync(
    path.resolve(__dirname, "../../src/components/common/FullScreenPanel.css"),
    "utf8",
  );
  const editorCss = fs.readFileSync(
    path.resolve(__dirname, "../../src/components/ProviderEditorPage.css"),
    "utf8",
  );
  const liquidGlassPagesCss = fs.readFileSync(
    path.resolve(__dirname, "../../src/theme/liquid-glass-pages.css"),
    "utf8",
  );

  it("imports ProviderEditorPage.css from FullScreenPanel so McpFormModal and all panel consumers get full styles", () => {
    expect(panelTsx).toContain('import "./FullScreenPanel.css";');
    expect(panelTsx).toContain('import "@/components/ProviderEditorPage.css";');
  });

  it("co-locates sidebar-hide and generic header rules in FullScreenPanel.css", () => {
    expect(panelCss).toContain(
      "body:not(.is-mac):has([data-fullscreen-panel]) .chimera-shell > aside",
    );
    expect(panelCss).toContain(
      ".chimera-shell:has(> .provider-editor-page[data-fullscreen-panel]) > aside",
    );
    expect(panelCss).toContain(
      "[data-fullscreen-panel]:not(.provider-editor-page)",
    );
  });

  it("keeps .provider-editor-page .provider-editor transparent against dynamic CSS load order", () => {
    const editorBlock = extractBlock(
      ".provider-editor-page .provider-editor",
      editorCss,
    );
    expect(editorBlock).toContain("background: transparent;");
    expect(editorBlock).not.toContain("linear-gradient(");

    const glassBlock = extractBlock(
      ".chimera-shell .provider-editor-page .provider-editor",
      liquidGlassPagesCss,
    );
    expect(glassBlock).toContain("background: transparent;");
  });
});
