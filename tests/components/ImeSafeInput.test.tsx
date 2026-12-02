import { fireEvent, render, screen } from "@testing-library/react";
import { useState } from "react";
import { describe, expect, it, vi } from "vitest";
import {
  ImeSafeInput,
  ImeSafeNativeInput,
  normalizeProviderKey,
} from "@/components/providers/forms/ImeSafeInput";
import { GenericToolProviderForm } from "@/components/providers/forms/GenericToolProviderForm";

describe.each([
  ["ImeSafeInput", ImeSafeInput],
  ["ImeSafeNativeInput", ImeSafeNativeInput],
])("%s (CS-P1-41 Chinese IME composition safety)", (_name, Component) => {
  it("buffers intermediate IME text until compositionEnd and suppresses duplicate post-composition change", () => {
    const onValueChange = vi.fn();

    function Controlled() {
      const [val, setVal] = useState("");
      return (
        <Component
          aria-label="ime-field"
          value={val}
          onValueChange={(next) => {
            onValueChange(next);
            setVal(next);
          }}
        />
      );
    }

    render(<Controlled />);
    const input = screen.getByLabelText("ime-field") as HTMLInputElement;

    fireEvent.compositionStart(input);
    fireEvent.change(input, { target: { value: "ni" } });
    fireEvent.change(input, { target: { value: "nihao" } });
    expect(input).toHaveValue("nihao");
    expect(onValueChange).not.toHaveBeenCalled();

    fireEvent.compositionEnd(input, { target: { value: "你好" } });
    expect(input).toHaveValue("你好");
    expect(onValueChange).toHaveBeenCalledTimes(1);
    expect(onValueChange).toHaveBeenCalledWith("你好");

    // Duplicate change emitted by some WebKit/Chromium engines right after compositionEnd
    fireEvent.change(input, { target: { value: "你好" } });
    expect(onValueChange).toHaveBeenCalledTimes(1);
  });

  it("defers normalize until compositionEnd instead of stripping marked text mid-input", () => {
    const onValueChange = vi.fn();

    function KeyField() {
      const [val, setVal] = useState("");
      return (
        <Component
          aria-label="provider-key"
          value={val}
          normalize={normalizeProviderKey}
          onValueChange={(next) => {
            onValueChange(next);
            setVal(next);
          }}
        />
      );
    }

    render(<KeyField />);
    const input = screen.getByLabelText("provider-key") as HTMLInputElement;

    fireEvent.compositionStart(input);
    fireEvent.change(input, { target: { value: "My_KEY中文" } });
    expect(input).toHaveValue("My_KEY中文");
    expect(onValueChange).not.toHaveBeenCalled();

    fireEvent.compositionEnd(input, { target: { value: "My-KEY-01中文" } });
    expect(input).toHaveValue("my-key-01");
    expect(onValueChange).toHaveBeenCalledTimes(1);
    expect(onValueChange).toHaveBeenCalledWith("my-key-01");
  });

  it("commits pending composition on blur if compositionEnd was skipped", () => {
    const onValueChange = vi.fn();
    render(
      <Component
        aria-label="blur-field"
        value=""
        onValueChange={onValueChange}
      />,
    );
    const input = screen.getByLabelText("blur-field") as HTMLInputElement;

    fireEvent.compositionStart(input);
    fireEvent.change(input, { target: { value: "草稿" } });
    expect(onValueChange).not.toHaveBeenCalled();

    fireEvent.blur(input, { target: { value: "草稿" } });
    expect(onValueChange).toHaveBeenCalledTimes(1);
    expect(onValueChange).toHaveBeenCalledWith("草稿");
  });

  it("does not overwrite draft while composing when parent value prop updates, and syncs once idle", () => {
    const { rerender } = render(
      <Component
        aria-label="sync-field"
        value="initial"
        onValueChange={vi.fn()}
      />,
    );
    const input = screen.getByLabelText("sync-field") as HTMLInputElement;

    fireEvent.compositionStart(input);
    fireEvent.change(input, { target: { value: "pinyin" } });

    rerender(
      <Component
        aria-label="sync-field"
        value="external-update"
        onValueChange={vi.fn()}
      />,
    );
    expect(input).toHaveValue("pinyin");

    fireEvent.compositionEnd(input, { target: { value: "中文" } });
    rerender(
      <Component
        aria-label="sync-field"
        value="synced-after-idle"
        onValueChange={vi.fn()}
      />,
    );
    expect(input).toHaveValue("synced-after-idle");
  });
});

describe("GenericToolProviderForm IME wiring (Kimi)", () => {
  it("keeps Kimi line name buffered during Chinese IME composition", () => {
    const onDirtyChange = vi.fn();
    const onNameChange = vi.fn();
    render(
      <GenericToolProviderForm
        appId="kimi"
        onSubmit={vi.fn()}
        onDirtyChange={onDirtyChange}
        onNameChange={onNameChange}
      />,
    );

    const nameInput = screen.getByLabelText("线路名称") as HTMLInputElement;
    onDirtyChange.mockClear();
    onNameChange.mockClear();

    fireEvent.compositionStart(nameInput);
    fireEvent.change(nameInput, { target: { value: "zhuxianlu" } });
    expect(nameInput).toHaveValue("zhuxianlu");
    expect(onDirtyChange).not.toHaveBeenCalled();

    fireEvent.compositionEnd(nameInput, { target: { value: "主线路" } });
    expect(nameInput).toHaveValue("主线路");
    expect(onDirtyChange).toHaveBeenCalledTimes(1);
    expect(onNameChange).toHaveBeenLastCalledWith("主线路");
  });
});
