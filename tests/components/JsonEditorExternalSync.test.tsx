// Adapted from farion1231/cc-switch 3817c2b2 (MIT)
import { EditorView } from "codemirror";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeAll, describe, expect, it, vi } from "vitest";
import { useState } from "react";
import JsonEditor from "@/components/JsonEditor";

beforeAll(() => {
  if (typeof Range !== "undefined" && !Range.prototype.getClientRects) {
    Range.prototype.getClientRects = () =>
      ({
        length: 0,
        item: () => null,
        [Symbol.iterator]: function* () {},
      }) as unknown as DOMRectList;
  }
  if (typeof Range !== "undefined" && !Range.prototype.getBoundingClientRect) {
    Range.prototype.getBoundingClientRect = () =>
      ({
        top: 0,
        left: 0,
        bottom: 0,
        right: 0,
        width: 0,
        height: 0,
        x: 0,
        y: 0,
        toJSON: () => ({}),
      }) as DOMRect;
  }
});

/**
 * Verifies the JsonEditor external-sync invariant against a real CodeMirror instance:
 * programmatic value prop updates are tagged with ExternalSync and never loop back into onChange,
 * while genuine user transactions still invoke the latest onChange callback.
 */
const CONFIG_A = JSON.stringify({ env: { A: "1" } }, null, 2);
const CONFIG_B = JSON.stringify({ env: { B: "2", C: "3" } }, null, 2);

function Harness({ onChange }: { onChange: (value: string) => void }) {
  const [value, setValue] = useState(CONFIG_A);
  return (
    <div>
      <button type="button" onClick={() => setValue(CONFIG_B)}>
        push-b
      </button>
      <JsonEditor
        value={value}
        onChange={(next) => {
          onChange(next);
          setValue(next);
        }}
      />
    </div>
  );
}

describe("JsonEditor external sync does not echo back into onChange", () => {
  it("updates the document on external value changes without firing onChange", async () => {
    const onChange = vi.fn();
    render(<Harness onChange={onChange} />);

    await waitFor(() =>
      expect(document.querySelector(".cm-content")).toBeTruthy(),
    );
    expect(onChange).not.toHaveBeenCalled();

    screen.getByText("push-b").click();

    await waitFor(() =>
      expect(document.querySelector(".cm-content")?.textContent).toContain("C"),
    );
    expect(onChange).not.toHaveBeenCalled();
  });

  it("uses the latest onChange closure when user edits arrive after prop swap", async () => {
    const first = vi.fn();
    const second = vi.fn();

    function SwapHarness() {
      const [useSecond, setUseSecond] = useState(false);
      const [value, setValue] = useState(CONFIG_A);
      return (
        <div>
          <button type="button" onClick={() => setUseSecond(true)}>
            swap
          </button>
          <JsonEditor
            value={value}
            onChange={(next) => {
              (useSecond ? second : first)(next);
              setValue(next);
            }}
          />
        </div>
      );
    }

    render(<SwapHarness />);
    await waitFor(() =>
      expect(document.querySelector(".cm-content")).toBeTruthy(),
    );

    fireEvent.click(screen.getByText("swap"));

    const editorEl = document.querySelector(".cm-editor") as HTMLElement | null;
    const view = editorEl ? EditorView.findFromDOM(editorEl) : null;
    expect(view).toBeTruthy();
    if (!view) {
      throw new Error("CodeMirror view was not attached to .cm-editor");
    }
    view.dispatch({ changes: { from: 0, to: 0, insert: " " } });

    await waitFor(() => expect(second).toHaveBeenCalled());
    expect(first).not.toHaveBeenCalled();
  });

  it("formats the CodeMirror document directly even when the parent does not re-render value (R1B-13)", async () => {
    const onChange = vi.fn();
    const unformatted = '{"a":1,"b":{"c":2}}';

    // Mirrors OpenCode in ProviderForm where onChange writes to RHF without re-rendering value.
    render(<JsonEditor value={unformatted} onChange={onChange} />);

    await waitFor(() =>
      expect(document.querySelector(".cm-editor")).toBeTruthy(),
    );

    fireEvent.click(screen.getByRole("button", { name: "格式化" }));

    const expected = JSON.stringify({ a: 1, b: { c: 2 } }, null, 2);
    const editorEl = document.querySelector(".cm-editor") as HTMLElement;
    const view = EditorView.findFromDOM(editorEl);
    expect(view?.state.doc.toString()).toBe(expected);
    expect(onChange).toHaveBeenCalledTimes(1);
    expect(onChange).toHaveBeenCalledWith(expected);
  });

  it("hides the Format button when readOnly is true (R1B-13)", async () => {
    const onChange = vi.fn();
    render(<JsonEditor value='{"a":1}' onChange={onChange} readOnly={true} />);

    await waitFor(() =>
      expect(document.querySelector(".cm-editor")).toBeTruthy(),
    );

    expect(
      screen.queryByRole("button", { name: "格式化" }),
    ).not.toBeInTheDocument();
  });

  it("does not invoke onChange when clicking Format on already-formatted JSON (R2B-14)", async () => {
    const onChange = vi.fn();
    const alreadyFormatted = JSON.stringify({ a: 1, b: { c: 2 } }, null, 2);

    render(<JsonEditor value={alreadyFormatted} onChange={onChange} />);

    await waitFor(() =>
      expect(document.querySelector(".cm-editor")).toBeTruthy(),
    );

    fireEvent.click(screen.getByRole("button", { name: "格式化" }));

    expect(onChange).not.toHaveBeenCalled();
  });
});
