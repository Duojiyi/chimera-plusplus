import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useDialogFocus } from "@/hooks/useDialogFocus";
import { Dialog, DialogContent, DialogTitle } from "@/components/ui/dialog";

function Surface({ close }: { close: () => void }) {
  const ref = useDialogFocus<HTMLDivElement>(close);
  return (
    <div ref={ref} role="dialog" tabIndex={-1}>
      <button data-autofocus disabled>
        暂不可用
      </button>
      <button tabIndex={-1}>跳过</button>
      <input type="hidden" />
      <button
        onKeyDown={(event) => {
          if (event.key === "Escape") event.preventDefault();
        }}
      >
        子菜单
      </button>
      <button>取消</button>
      <button disabled tabIndex={0}>
        处理中
      </button>
      <div hidden>
        <button>隐藏操作</button>
      </div>
    </div>
  );
}

describe("dialog keyboard boundaries", () => {
  it("respects consumed and composing Escape before closing the outer surface", () => {
    const close = vi.fn();
    render(<Surface close={close} />);
    fireEvent.keyDown(screen.getByText("子菜单"), { key: "Escape" });
    fireEvent.keyDown(screen.getByText("取消"), {
      key: "Escape",
      isComposing: true,
    });
    fireEvent.keyDown(screen.getByText("取消"), {
      key: "Escape",
      keyCode: 229,
    });
    expect(close).not.toHaveBeenCalled();
    fireEvent.keyDown(screen.getByText("取消"), { key: "Escape" });
    expect(close).toHaveBeenCalledOnce();
  });

  it("wraps focus between usable controls, including when a disabled target requested autofocus", async () => {
    render(<Surface close={vi.fn()} />);
    const first = screen.getByText("子菜单");
    const last = screen.getByText("取消");
    await waitFor(() => expect(first).toHaveFocus());
    fireEvent.keyDown(first, { key: "Tab", shiftKey: true });
    expect(last).toHaveFocus();
    fireEvent.keyDown(last, { key: "Tab" });
    expect(first).toHaveFocus();
  });

  it("keeps a Radix dialog open while cancelling IME composition", () => {
    const onChange = vi.fn();
    const onEscape = vi.fn();
    render(
      <Dialog open onOpenChange={onChange}>
        <DialogContent aria-describedby={undefined} onEscapeKeyDown={onEscape}>
          <DialogTitle>编辑备注</DialogTitle>
          <input aria-label="备注" />
        </DialogContent>
      </Dialog>,
    );
    const input = screen.getByRole("textbox");
    fireEvent.keyDown(input, { key: "Escape", isComposing: true });
    expect(onEscape).not.toHaveBeenCalled();
    expect(onChange).not.toHaveBeenCalled();
    fireEvent.keyDown(input, { key: "Escape" });
    expect(onEscape).toHaveBeenCalledOnce();
    expect(onChange).toHaveBeenCalledWith(false);
  });
});
