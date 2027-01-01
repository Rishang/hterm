/**
 * The explorer's form of a path the user typed. A Windows drive path becomes
 * `/C:/Users/me`, as the server writes it; anything else is left alone.
 * @param {string} input
 * @returns {string}
 */
export function explorerPath(input) {
  const path = input.trim() || "/";
  const drive = /^\/?([a-z]):(?=[\\/]|$)(.*)$/i.exec(path);
  if (!drive) return path;
  return `/${drive[1].toUpperCase()}:${drive[2].replace(/[\\/]+/g, "/").replace(/\/$/, "")}`;
}
