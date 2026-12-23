import { render } from "@testing-library/react";
import * as core from "@tauri-apps/api/core";
import { expect, it, vi } from "vitest";
import { ThemeProvider } from "@/components/theme-provider";

it("only syncs the window theme when a desktop bridge is available", () => {
  const invoke = vi.spyOn(core, "invoke").mockResolvedValue(undefined);
  const previous = document.documentElement.className;
  try {
    const preview = render(
      <ThemeProvider forceTheme="light">preview</ThemeProvider>,
    );
    expect(document.documentElement).toHaveClass("light");
    expect(invoke).not.toHaveBeenCalled();
    preview.unmount();

    vi.stubGlobal("__TAURI_INTERNALS__", {});
    render(<ThemeProvider forceTheme="light">desktop</ThemeProvider>);
    expect(invoke).toHaveBeenCalledExactlyOnceWith("set_window_theme", {
      theme: "light",
    });
  } finally {
    invoke.mockRestore();
    vi.unstubAllGlobals();
    document.documentElement.className = previous;
  }
});
