// A name edited in place; an emptied one goes back to what it was when the
// field is left.

import { useRef, useState } from "react";

import { Field } from "../ui/kit.tsx";

export function NameField(props: { label: string; name: string; onChange: (name: string) => void }) {
  const before = useRef(props.name);
  /** What is typed while it is not a name; null shows the name itself, also when another device renames it. */
  const [draft, setDraft] = useState<string | null>(null);
  return (
    <Field
      label={props.label}
      value={draft ?? props.name}
      onChange={(text) => {
        setDraft(text.trim() === "" ? text : null);
        if (text.trim() !== "") props.onChange(text);
      }}
      onFocus={() => (before.current = props.name)}
      onBlur={() => {
        if (draft !== null) props.onChange(before.current);
        setDraft(null);
      }}
      style={{ fontSize: 20, fontWeight: "600" }}
    />
  );
}
