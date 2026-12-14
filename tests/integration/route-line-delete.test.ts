import { describe, expect, it } from "vitest";
import fs from "node:fs";
import path from "node:path";

const app = fs.readFileSync(
  path.resolve(__dirname, "../../src/ChimeraApp.tsx"),
  "utf8",
);
const alertDialog = fs.readFileSync(
  path.resolve(__dirname, "../../src/components/AlertConfirmDialog.tsx"),
  "utf8",
);
const css = fs.readFileSync(
  path.resolve(__dirname, "../../src/chimera.css"),
  "utf8",
);

describe("route manager confirmed deletion", () => {
  it("requests deletion from a separate accessible action without opening the editor or closing the manager", () => {
    const button = app.slice(
      app.indexOf('className="route-line-edit route-line-delete"'),
      app.indexOf('className="route-line-edit route-line-delete"') + 1000,
    );
    expect(button).toContain("aria-label={`删除${lineName(provider)}`}");
    expect(button).toContain("onClick={() => void onDelete(provider)}");
    expect(button).not.toContain("setManagerOpen(false)");
    expect(button).not.toContain("onEdit(provider)");
    const entry = app.match(/onDelete=\{\(provider\) => \{([\s\S]*?)\}\}/)?.[1];
    expect(entry).toBeDefined();
    expect(entry).toContain('setEditorAppId("codex")');
    expect(entry).toContain("setPendingProviderDelete(provider)");
    expect(entry).not.toMatch(/\bdeleteProvider\s*\(|providersApi\.delete/);
    expect(app).toMatch(
      /isOfficialLine\(provider\)\s*\?\s*\([\s\S]*?由 Codex 管理[\s\S]*?:\s*\(\s*<div className="route-line-actions">/,
    );
  });

  it("uses the shared confirmation dialog and deletes only after confirmation", () => {
    const start = app.indexOf("      {pendingProviderDelete && (");
    expect(start).toBeGreaterThan(0);
    const confirmation = app.slice(
      start,
      app.indexOf("      {pendingModelReload", start),
    );
    expect(confirmation).toContain("<ConfirmProviderDelete");
    expect(confirmation).toContain("provider={pendingProviderDelete}");
    expect(confirmation).toContain(
      "onCancel={() => setPendingProviderDelete(null)}",
    );
    expect(confirmation).toMatch(
      /onConfirm=\{async \(\) => \{\s*if \(await deleteProvider\(pendingProviderDelete, editorAppId\)\) \{\s*setPendingProviderDelete\(null\);/,
    );

    const dialogStart = app.indexOf("function ConfirmProviderDelete(");
    expect(dialogStart).toBeGreaterThan(0);
    const dialog = app.slice(
      dialogStart,
      app.indexOf("function ConfirmModelReload(", dialogStart),
    );
    expect(dialog).toContain("<AlertConfirmDialog");
    expect(dialog).toContain('titleId="provider-delete-title"');
    expect(dialog).toContain('confirmLabel="删除线路"');
    expect(dialog).toContain('confirmTone="danger"');
    expect(dialog).not.toContain("providersApi.delete");
    expect(alertDialog).toContain('role="alertdialog"');
    expect(alertDialog).toContain("useDialogFocus<HTMLElement>(");
    expect(alertDialog).toContain("if (!busy) onCancel();");
  });

  it("protects the active line and prevents deletion while another operation is running", () => {
    const button = app.slice(
      app.indexOf('className="route-line-edit route-line-delete"'),
      app.indexOf('className="route-line-edit route-line-delete"') + 1000,
    );
    expect(button).toMatch(
      /disabled=\{\s*active\s*\|\|\s*Boolean\(deletingProviderId\)\s*\|\|\s*Boolean\(switchingId\)/,
    );
    expect(button).toContain("当前线路正在使用，请先切换到其他线路");
    expect(button).toContain("LoaderCircle");
    const handler = app.slice(
      app.indexOf("  const deleteProvider ="),
      app.indexOf("  const fetchModels ="),
    );
    expect(handler).toMatch(
      /if \(providerDeleteInFlightRef\.current \|\| lineSwitchInFlight\.current\)\s*return false;/,
    );
  });

  it("shares backend deletion, refreshes the list, and resets the guard on failure", () => {
    const handler = app.slice(
      app.indexOf("  const deleteProvider ="),
      app.indexOf("  const fetchModels ="),
    );
    expect(handler).toContain("providersApi.delete(provider.id, appId)");
    expect(handler).not.toContain(
      "providersApi.delete(provider.id, editorAppId)",
    );
    expect(handler).toContain(
      'if (!deleted) throw new Error("线路未删除，请重试")',
    );
    expect(handler).toContain("await loadProviders();");
    expect(handler).toContain('toast.error("删除失败"');
    expect(handler).toMatch(
      /finally\s*\{\s*providerDeleteInFlightRef.current = false;\s*setDeletingProviderId\(null\);/,
    );
    expect(app).toContain(
      "if (await deleteProvider(pendingProviderDelete, editorAppId))",
    );
  });

  it("keeps the edit and delete actions together with distinct danger styling", () => {
    expect(css).toMatch(/\.route-line-actions\s*\{[^}]*display: flex;/);
    expect(css).toContain(".route-line-delete:hover:not(:disabled)");
    expect(css).toContain(".route-line-actions button:disabled");
  });
});
