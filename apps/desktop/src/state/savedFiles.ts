/**
 * Remembers which files were saved from which tab, so that a save from another tab does not
 * silently replace them.
 */
export class SavedFiles {
  private writes: { tabId: string; path: string }[] = [];
  private openedAt = new Map<string, number>();

  /** Call before reading the file of a new tab: later writes are not in what it shows. */
  opening(tabId: string): void {
    this.openedAt.set(tabId, this.writes.length);
  }

  wrote(tabId: string, path: string): void {
    this.writes.push({ tabId, path });
  }

  /** The present, for a destination the user is about to choose in a dialog. */
  now(): number {
    return this.writes.length;
  }

  /** When `tabId` last had the content of its own file `path`: opened from it or saved to it. */
  lastInSync(tabId: string, path: string): number {
    const own = this.writes.map((w) => w.tabId === tabId && w.path === path).lastIndexOf(true);
    return Math.max(this.openedAt.get(tabId) ?? 0, own + 1);
  }

  /**
   * Files a save from `tabId` must not replace: all those saved from tabs that are still
   * open, and those saved from closed tabs after `since`, which the user cannot have known
   * about when choosing the destination.
   */
  ofOtherTabs(tabId: string, since: number, openTabIds: string[]): string[] {
    const paths = this.writes
      .filter((w, i) => w.tabId !== tabId && (i >= since || openTabIds.includes(w.tabId)))
      .map((w) => w.path);
    return [...new Set(paths)];
  }
}
