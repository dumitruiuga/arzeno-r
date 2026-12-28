import React, { useState } from 'react';

interface NumberFieldProps {
  value: number;
  min: number;
  max: number;
  onChange: (value: number) => void;
}

/**
 * A number with limits that can be typed freely. The limits are applied when the field is left, not on every key:
 * otherwise clearing it brought a default back at once, and "90" could not be typed where the minimum is 50.
 */
export const NumberField: React.FC<NumberFieldProps> = ({ value, min, max, onChange }) => {
  // What is being typed; null while the field shows the saved value.
  const [draft, setDraft] = useState<string | null>(null);
  return (
    <input
      type="number"
      className="settings-field"
      min={min}
      max={max}
      value={draft ?? value}
      onChange={(e) => {
        const text = e.target.value;
        setDraft(text);
        const typed = Number.parseInt(text, 10);
        if (typed >= min && typed <= max) onChange(typed);
      }}
      onBlur={() => {
        const typed = Number.parseInt(draft ?? '', 10);
        if (!Number.isNaN(typed)) onChange(Math.min(max, Math.max(min, typed)));
        setDraft(null);
      }}
    />
  );
};
