// Shared by CodeMirror and the server-rendered examples. Only use the line
// and cursor from StringStream so static snippets never load the editor.
export type ModeState = {
  string: string | null;
  key: boolean;
  stack: ("{" | "[")[];
};
type Cursor = { string: string; pos: number };

export function startState(): ModeState {
  return { string: null, key: true, stack: [] };
}

function inString(stream: Cursor, state: ModeState) {
  const close = state.string!;
  const line = stream.string;
  while (stream.pos < line.length) {
    if (line.startsWith(close, stream.pos)) {
      stream.pos += close.length;
      state.string = null;
      break;
    }
    if (
      close.startsWith('"') &&
      line[stream.pos] === "\\" &&
      stream.pos + 1 < line.length
    )
      stream.pos++;
    stream.pos++;
  }
  if (close.length === 1) state.string = null;
  return state.key ? "propertyName" : "string";
}

// A key until its '=' and then a value. Track inline tables and arrays so
// nested keys are highlighted even when the table spans several lines.
export function token(stream: Cursor, state: ModeState) {
  if (state.string) return inString(stream, state);
  if (stream.pos === 0 && !state.stack.length) state.key = true;
  const rest = stream.string.slice(stream.pos);
  function match(pattern: RegExp) {
    const text = pattern.exec(rest)?.[0];
    if (text) stream.pos += text.length;
    return text;
  }
  if (match(/^\s+/)) return null;
  if (rest[0] === "#") {
    stream.pos = stream.string.length;
    return "comment";
  }
  if (state.key && !state.stack.length && match(/^\[\[?[^\]]*\]\]?/))
    return "heading";
  const quote = match(/^('''|"""|'|")/);
  if (quote) {
    state.string = quote;
    return inString(stream, state);
  }
  if (state.key) {
    if (match(/^[A-Za-z0-9_-]+/)) return "propertyName";
    stream.pos++;
    if (rest[0] === ".") return "punctuation";
    if (rest[0] === "=") {
      state.key = false;
      return "operator";
    }
    if (rest[0] === "}") {
      state.stack.pop();
      state.key = false;
      return "bracket";
    }
    return null;
  }
  if (match(/^(true|false)\b/)) return "bool";
  if (
    match(
      /^\d{4}-\d{2}-\d{2}([Tt ]\d{2}:\d{2}(:\d{2}(\.\d+)?)?([Zz]|[+-]\d{2}:\d{2})?)?/,
    )
  )
    return "atom";
  if (
    match(
      /^[+-]?(0x[0-9a-fA-F_]+|0o[0-7_]+|0b[01_]+|inf|nan|\d[\d_]*(\.\d[\d_]*)?([eE][+-]?\d[\d_]*)?)/,
    )
  )
    return "number";
  const char = rest[0];
  stream.pos++;
  if (char === "{" || char === "[") {
    state.stack.push(char);
    state.key = char === "{";
    return "bracket";
  }
  if (char === "]" || char === "}") {
    state.stack.pop();
    return "bracket";
  }
  if (char === ",") {
    if (state.stack.at(-1) === "{") state.key = true;
    return "punctuation";
  }
  return null;
}

export function tokens(code: string) {
  const parts: { text: string; kind: ReturnType<typeof token> }[] = [];
  const state = startState();
  for (const line of code.split("\n")) {
    const cursor = { string: line, pos: 0 };
    while (cursor.pos < line.length) {
      const start = cursor.pos;
      const kind = token(cursor, state);
      parts.push({ text: line.slice(start, cursor.pos), kind });
    }
    parts.push({ text: "\n", kind: null });
  }
  parts.pop();
  return parts;
}
