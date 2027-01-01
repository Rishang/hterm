// Saves open file tabs. Lives outside the editor components because a pending
// save must outlive the pane: switching tabs destroys the pane, and a save tied
// to it would be dropped or would write to whichever tab is shown next.

/**
 * @typedef {object} SavableTab
 * @property {string} path
 * @property {string} content last loaded or saved text, with LF line breaks
 * @property {string} editContent text in the editor, with LF line breaks
 * @property {string} disk exact text last seen on disk
 * @property {string} eol line break used by the file on disk
 * @property {string} saveStatus "" | "saving" | "saved" | "error" | "conflict"
 * @property {string} [saveError]
 */

/**
 * The editor always works with LF, so the file's own line break is remembered
 * and restored on save. A file that mixes them is saved with its most common one.
 * @param {string} text
 */
export function detectEol(text) {
  const crlf = text.split("\r\n").length - 1;
  const cr = text.split("\r").length - 1 - crlf;
  const lf = text.split("\n").length - 1 - crlf;
  if (crlf > lf && crlf >= cr) return "\r\n";
  return cr > lf ? "\r" : "\n";
}

/** @param {string} text */
export const toLf = (text) => text.replace(/\r\n?/g, "\n");

/** @param {string} text text with LF line breaks @param {string} eol */
export const fromLf = (text, eol) => (eol === "\n" ? text : text.replaceAll("\n", eol));

/** @param {SavableTab} tab */
export const isModified = (tab) => tab.editContent !== tab.content;

/**
 * @param {object} deps
 * @param {(path: string) => Promise<string | null>} deps.read text on disk, or null when it is gone or not text
 * @param {(path: string, text: string) => Promise<unknown>} deps.write
 * @param {() => { enabled: boolean, delay: number }} deps.autosave
 */
export function createFileSaver({ read, write, autosave }) {
  /** @type {WeakMap<SavableTab, ReturnType<typeof setTimeout>>} */
  const timers = new WeakMap();
  /** Last save of each tab; the next one waits for it. @type {WeakMap<SavableTab, Promise<boolean>>} */
  const running = new WeakMap();

  /** @param {SavableTab} tab @param {boolean} overwrite */
  async function saveNow(tab, overwrite) {
    if (!isModified(tab) && !overwrite) {
      if (tab.saveStatus === "error") tab.saveStatus = ""; // the failed edit was undone
      return true;
    }
    const { path, editContent } = tab;
    const text = fromLf(editContent, tab.eol);
    tab.saveStatus = "saving";
    try {
      // Something else (git, a formatter, another tab) may have changed the file
      // since it was loaded. Ask the user instead of writing over that.
      if (!overwrite) {
        const disk = await read(path);
        if (disk !== tab.disk && disk !== text) {
          tab.saveStatus = "conflict";
          return false;
        }
      }
      await write(path, text);
      tab.disk = text;
      tab.content = editContent;
      tab.saveStatus = "saved";
      setTimeout(() => {
        if (tab.saveStatus === "saved") tab.saveStatus = "";
      }, 2000);
      return true;
    } catch (error) {
      tab.saveStatus = "error";
      tab.saveError = error instanceof Error ? error.message : String(error);
      return false;
    }
  }

  /**
   * Save now, after any save of this tab that is still running.
   * @param {SavableTab} tab @param {{ overwrite?: boolean }} [options] `overwrite` skips the changed-on-disk check
   * @returns {Promise<boolean>} whether the text was written (or had no changes)
   */
  function save(tab, { overwrite = false } = {}) {
    clearTimeout(timers.get(tab));
    const next = (running.get(tab) ?? Promise.resolve(true)).then(() => saveNow(tab, overwrite));
    running.set(tab, next);
    return next;
  }

  /** Autosave after the configured delay. Call on every edit. @param {SavableTab} tab */
  function schedule(tab) {
    clearTimeout(timers.get(tab));
    // A conflict waits for the user's choice; a failed save retries on the next edit.
    if (!autosave().enabled || tab.saveStatus === "conflict") return;
    timers.set(tab, setTimeout(() => {
      if (autosave().enabled) void save(tab);
    }, autosave().delay));
  }

  return { save, schedule };
}
