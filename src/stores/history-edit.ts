import { invoke } from "@tauri-apps/api/core";
import { create } from "zustand";
import { clearCachedTextPreviewContent } from "@/components/text-preview";
import { useClipboardStore, type ClipboardItem } from "./clipboard";

type Phase = "loading" | "ready" | "pending" | "saving" | "saved" | "failed" | "unavailable";
type Notice = "saved" | "undoFailed" | null;
interface View {
  id: number | null;
  text: string;
  phase: Phase;
  closing: boolean;
  notice: Notice;
}

const initial: View = { id: null, text: "", phase: "ready", closing: false, notice: null };
export const useHistoryEdit = create<View>(() => initial);

// One active card, one in-memory undo slot. Keep writes serialized even when the
// virtualized list recycles a card or focus leaves while an IPC call is pending.
let current: ReturnType<typeof makeSession> | undefined;
let last: ReturnType<typeof makeSession> | undefined;
let expiry: ReturnType<typeof setTimeout> | undefined;
let opening = 0;
let escapeUntil = 0;

function makeSession(id: number) {
  const session = crypto.randomUUID();
  let timer: ReturnType<typeof setTimeout> | undefined;
  let original = "";
  let saved = "";
  let hash = "";
  let composing = false;
  let loaded = false;
  let dirty = false;
  let ending: Promise<boolean> | undefined;
  let queue = Promise.resolve(true);

  const patch = (changes: Partial<View>) => {
    if (current === api) useHistoryEdit.setState(changes);
  };

  async function load() {
    try {
      const detail = await invoke<ClipboardItem | null>("get_clipboard_item", { id });
      if (current !== api) return;
      if (!detail || typeof detail.text_content !== "string" || !detail.content_hash) {
        patch({ phase: "unavailable" });
        return;
      }
      original = saved = detail.text_content;
      hash = detail.content_hash;
      loaded = true;
      patch({ text: original, phase: "ready" });
    } catch {
      patch({ phase: "unavailable" });
    }
  }

  function forget() {
    void invoke("forget_history_edit", { session }).catch(() => {});
  }

  async function write(value: string) {
    if (value === saved) {
      if (useHistoryEdit.getState().text === value) patch({ phase: dirty ? "saved" : "ready" });
      return true;
    }
    const restore = value === original;
    patch({ phase: "saving" });
    try {
      hash = await invoke<string>("edit_history_text", {
        session, id, expectedHash: hash, newText: restore ? null : value,
      });
      saved = value;
      dirty = true;
      clearCachedTextPreviewContent(id);
      if (useHistoryEdit.getState().text === value) patch({ phase: "saved" });
      return true;
    } catch {
      patch({ phase: "failed" });
      return false;
    }
  }

  function change(text: string) {
    if (ending || !loaded) return;
    clearTimeout(timer);
    patch({ text, phase: "pending" });
    if (composing || !text.trim()) return;
    timer = setTimeout(() => {
      queue = queue.then(() => write(text));
    }, 600);
  }

  function finish(undo = false): Promise<boolean> {
    if (ending) return ending;
    clearTimeout(timer);
    const { text } = useHistoryEdit.getState();
    // An empty or uncommitted composition must never become a deletion.
    const target = undo ? original : composing ? saved : text.trim() ? text : original;
    patch({ closing: true });
    ending = queue.then(async () => {
      if (loaded && !(await write(target))) {
        ending = undefined;
        patch({ closing: false, phase: "failed" });
        return false;
      }
      if (current !== api) return true;
      current = undefined;
      const offer = saved !== original;
      useHistoryEdit.setState({ ...initial, notice: offer ? "saved" : null });
      if (offer) {
        last = api;
        expiry = setTimeout(dismissEditNotice, 6500);
      } else {
        forget();
      }
      if (dirty) await useClipboardStore.getState().refresh();
      return true;
    });
    return ending;
  }

  const api = {
    load, change, finish, forget,
    composing: (active: boolean) => {
      composing = active;
      if (active) clearTimeout(timer);
    },
    isComposing: () => composing,
    restore: () => write(original),
  };
  return api;
}

export function dismissEditNotice() {
  clearTimeout(expiry);
  last?.forget();
  last = undefined;
  useHistoryEdit.setState({ notice: null });
}

let restoring: Promise<void> | undefined;
export function undoRecentEdit() {
  if (!last || restoring) return;
  const target = last;
  clearTimeout(expiry);
  useHistoryEdit.setState({ notice: null });
  restoring = target.restore().then(async (ok) => {
    dismissEditNotice();
    if (ok) await useClipboardStore.getState().refresh();
    else {
      useHistoryEdit.setState({ notice: "undoFailed" });
      expiry = setTimeout(dismissEditNotice, 4500);
    }
  }).finally(() => { restoring = undefined; });
  return restoring;
}

export async function startHistoryEdit(id: number) {
  const request = ++opening;
  if (restoring) await restoring;
  if (current && !(await current.finish())) return;
  if (request !== opening) return;
  dismissEditNotice();
  current = makeSession(id);
  useHistoryEdit.setState({ ...initial, id, phase: "loading" });
  await current.load();
}

export function changeHistoryText(text: string) {
  current?.change(text);
}

export function composingHistoryText(active: boolean) {
  current?.composing(active);
}

export function finishHistoryEdit(undo = false) {
  return current?.finish(undo);
}

// The Windows hook and the DOM report the same Escape. Consume both without
// dismissing the clipboard window or interrupting a Chinese IME composition.
export function handleEditEscape() {
  if (!current) return performance.now() < escapeUntil;
  escapeUntil = performance.now() + 200;
  if (!current.isComposing()) void current.finish(true);
  return true;
}
