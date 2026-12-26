import { strToU8, zipSync } from "fflate";

// Only explicit filenames in the docs become archive paths.
export function namedFiles(source: string) {
  const files: Record<string, string> = {};
  for (const [, name, body] of source.matchAll(
    /^```\w+ \[([^\]]+)\]\r?\n([\s\S]*?)^```/gm,
  )) {
    if (
      !name
        .split("/")
        .every((part) => /^[.\w-]+$/.test(part) && /[\w-]/.test(part)) ||
      Object.hasOwn(files, name)
    ) {
      throw new Error("Invalid or duplicate example file: " + name);
    }
    files[name] = body;
  }
  return files;
}

export function archive(files: Record<string, string>) {
  const entries = Object.fromEntries(
    Object.entries(files).map(([name, text]) => [name, strToU8(text)]),
  );
  // Fix the timestamp so identical examples produce identical downloads.
  const zip = zipSync(entries, { mtime: new Date(2000, 0, 1) });
  return "data:application/zip;base64," + Buffer.from(zip).toString("base64");
}
