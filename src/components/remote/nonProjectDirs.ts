/**
 * SwitchTether: a working directory that is not a project — a drive or file-system root, a home
 * directory, a temporary directory, or the per-chat folder Codex Desktop creates for a chat
 * without a project (`<Documents>/Codex/<YYYY-MM-DD>/<slug>`). Mirrors
 * `SessionSummary::is_non_project_dir` in the Remote Core and the Android app; the cases are shared
 * in `protocol/fixtures/non_project_dirs.json`. Path shapes only, any host OS.
 *
 * The session manager lists conversations in such folders under one "no project" group instead of
 * one group per scratch folder.
 */
export const isNonProjectDir = (dir: string): boolean => {
  const parts = dir
    .split(/[\\/]/)
    .filter((p) => p.length > 0)
    .map((p) => p.toLowerCase());
  const rest =
    parts[0]?.length === 2 && parts[0].endsWith(":") ? parts.slice(1) : parts;
  const [first, second] = rest;
  if (rest.length === 0) return true;
  if (rest.length === 1 && (first === "~" || first === "root")) return true;
  if (rest.length === 2 && (first === "users" || first === "home")) return true;
  if (first === "tmp" || first === "temp") return true;
  if (first === "var" && (second === "tmp" || second === "folders"))
    return true;
  if (first === "private" && (second === "tmp" || second === "var"))
    return true;
  if (first === "windows" && second === "temp") return true;
  for (let i = 0; i + 2 < rest.length; i++) {
    if (
      rest[i] === "appdata" &&
      rest[i + 1] === "local" &&
      rest[i + 2] === "temp"
    ) {
      return true;
    }
  }
  const n = rest.length;
  return (
    n >= 4 &&
    rest[n - 4] === "documents" &&
    rest[n - 3] === "codex" &&
    /^\d{4}-\d{2}-\d{2}$/.test(rest[n - 2])
  );
};
