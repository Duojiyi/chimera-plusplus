import { fireEvent, render, screen } from "@testing-library/react";
import { useState } from "react";
import { useForm } from "react-hook-form";
import { describe, expect, it, vi } from "vitest";
import { Form } from "@/components/ui/form";
import {
  ImeSafeInput,
  ImeSafeNativeInput,
  normalizeProviderKey,
} from "@/components/providers/forms/ImeSafeInput";
import { GenericToolProviderForm } from "@/components/providers/forms/GenericToolProviderForm";
import {
  BasicFormFields,
  MoreInfoFields,
} from "@/components/providers/forms/BasicFormFields";
import EndpointSpeedTest from "@/components/providers/forms/EndpointSpeedTest";
import type { ProviderFormData } from "@/lib/schemas/provider";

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

describe("BasicFormFields & MoreInfoFields IME safety (R1B-14)", () => {
  it("buffers Chinese IME composition on 线路名称 and 备注 until compositionEnd", () => {
    let latestValues: () => ProviderFormData = () =>
      ({}) as ProviderFormData;

    function BasicFormHarness() {
      const form = useForm<ProviderFormData>({
        defaultValues: {
          name: "",
          notes: "",
          websiteUrl: "",
          settingsConfig: "{}",
        },
      });
      latestValues = () => form.getValues();
      return (
        <Form {...form}>
          <form>
            <BasicFormFields form={form} />
            <MoreInfoFields form={form} />
          </form>
        </Form>
      );
    }

    render(<BasicFormHarness />);

    const nameInput = screen.getByLabelText("线路名称 *") as HTMLInputElement;
    fireEvent.compositionStart(nameInput);
    fireEvent.change(nameInput, { target: { value: "ceshi" } });
    expect(nameInput).toHaveValue("ceshi");
    expect(latestValues().name).toBe("");

    fireEvent.compositionEnd(nameInput, { target: { value: "测试线路" } });
    expect(nameInput).toHaveValue("测试线路");
    expect(latestValues().name).toBe("测试线路");

    const notesInput = screen.getByLabelText("备注") as HTMLInputElement;
    fireEvent.compositionStart(notesInput);
    fireEvent.change(notesInput, { target: { value: "beizhu" } });
    expect(notesInput).toHaveValue("beizhu");
    expect(latestValues().notes).toBe("");

    fireEvent.compositionEnd(notesInput, { target: { value: "公司专用" } });
    expect(notesInput).toHaveValue("公司专用");
    expect(latestValues().notes).toBe("公司专用");
  });
});

describe("EndpointSpeedTest Enter IME composition guard (R1B-14)", () => {
  it("ignores Enter while IME is composing and submits on normal Enter", () => {
    const onCustomEndpointsChange = vi.fn();

    render(
      <EndpointSpeedTest
        appId="claude"
        value="https://api.example.com"
        onChange={vi.fn()}
        initialEndpoints={[{ url: "https://api.example.com", isCustom: false }]}
        visible={true}
        onClose={vi.fn()}
        autoSelect={false}
        onAutoSelectChange={vi.fn()}
        onCustomEndpointsChange={onCustomEndpointsChange}
      />,
    );

    const input = screen.getByPlaceholderText(
      "endpointTest.addEndpointPlaceholder",
    ) as HTMLInputElement;

    fireEvent.change(input, { target: { value: "https://ime.example.com" } });

    // Composing Enter via isComposing=true must NOT submit
    const composingEvent = new KeyboardEvent("keydown", {
      key: "Enter",
      bubbles: true,
      cancelable: true,
      isComposing: true,
    });
    input.dispatchEvent(composingEvent);
    expect(screen.queryByText("https://ime.example.com")).not.toBeInTheDocument();

    // Composing Enter via keyCode=229 must NOT submit
    fireEvent.keyDown(input, { key: "Enter", keyCode: 229 });
    expect(screen.queryByText("https://ime.example.com")).not.toBeInTheDocument();

    // Regular Enter submits the endpoint
    fireEvent.keyDown(input, { key: "Enter" });
    expect(screen.getByText("https://ime.example.com")).toBeInTheDocument();
  });
});
