// Adapted from farion1231/cc-switch 646b3d57 (MIT)
import * as React from "react";
import { Input, type InputProps } from "@/components/ui/input";

export interface ImeSafeInputProps extends Omit<
  InputProps,
  "defaultValue" | "onChange" | "value"
> {
  value: string;
  onValueChange: (value: string) => void;
  normalize?: (value: string) => string;
}

export function normalizeProviderKey(value: string): string {
  return value.toLowerCase().replace(/[^a-z0-9-]/g, "");
}

function useImeSafeHandlers({
  value,
  onValueChange,
  normalize,
  onBlur,
  onCompositionStart,
  onCompositionEnd,
}: Pick<
  ImeSafeInputProps,
  | "value"
  | "onValueChange"
  | "normalize"
  | "onBlur"
  | "onCompositionStart"
  | "onCompositionEnd"
>) {
  const composingRef = React.useRef(false);
  const externalValueRef = React.useRef(value);
  const [draft, setDraft] = React.useState(value);

  React.useEffect(() => {
    externalValueRef.current = value;
    if (!composingRef.current) {
      setDraft(value);
    }
  }, [value]);

  const commit = React.useCallback(
    (rawValue: string) => {
      const nextValue = normalize ? normalize(rawValue) : rawValue;
      setDraft(nextValue);

      // Optimistically track the committed value. This also suppresses the
      // duplicate input event that some engines emit after compositionend.
      if (nextValue !== externalValueRef.current) {
        externalValueRef.current = nextValue;
        onValueChange(nextValue);
      }
    },
    [normalize, onValueChange],
  );

  return {
    value: draft,
    onChange: (event: React.ChangeEvent<HTMLInputElement>) => {
      const nextValue = event.currentTarget.value;
      if (composingRef.current) {
        setDraft(nextValue);
        return;
      }
      commit(nextValue);
    },
    onBlur: (event: React.FocusEvent<HTMLInputElement>) => {
      if (composingRef.current) {
        // Some WebKit window-switch paths blur the input without first
        // delivering compositionend. Commit the marked text once and
        // leave the duplicate-event guard armed for a late event.
        composingRef.current = false;
        commit(event.currentTarget.value);
      } else {
        // Reconcile draft and baseline if parent rejected or normalized
        // a committed value back to its previous prop.
        externalValueRef.current = value;
        setDraft(value);
      }
      onBlur?.(event);
    },
    onCompositionStart: (event: React.CompositionEvent<HTMLInputElement>) => {
      composingRef.current = true;
      setDraft(event.currentTarget.value);
      onCompositionStart?.(event);
    },
    onCompositionEnd: (event: React.CompositionEvent<HTMLInputElement>) => {
      const finalValue = event.currentTarget.value;
      composingRef.current = false;
      commit(finalValue);
      onCompositionEnd?.(event);
    },
  };
}

/**
 * Keeps IME marked text local until composition finishes so parent renders
 * cannot overwrite the browser-managed composition range mid-input.
 *
 * Uses the shared shadcn `<Input>` styling.
 */
const ImeSafeInput = React.forwardRef<HTMLInputElement, ImeSafeInputProps>(
  (
    {
      value,
      onValueChange,
      normalize,
      onBlur,
      onCompositionStart,
      onCompositionEnd,
      ...props
    },
    ref,
  ) => {
    const imeProps = useImeSafeHandlers({
      value,
      onValueChange,
      normalize,
      onBlur,
      onCompositionStart,
      onCompositionEnd,
    });

    return <Input {...props} {...imeProps} ref={ref} />;
  },
);

ImeSafeInput.displayName = "ImeSafeInput";

/**
 * Native `<input>` variant with identical IME composition buffering and zero
 * extra CSS classes, for `.editor-form` / line-editor fields styled by CSS.
 */
const ImeSafeNativeInput = React.forwardRef<
  HTMLInputElement,
  ImeSafeInputProps
>(
  (
    {
      value,
      onValueChange,
      normalize,
      onBlur,
      onCompositionStart,
      onCompositionEnd,
      ...props
    },
    ref,
  ) => {
    const imeProps = useImeSafeHandlers({
      value,
      onValueChange,
      normalize,
      onBlur,
      onCompositionStart,
      onCompositionEnd,
    });

    return <input {...props} {...imeProps} ref={ref} />;
  },
);

ImeSafeNativeInput.displayName = "ImeSafeNativeInput";

export { ImeSafeInput, ImeSafeNativeInput };
