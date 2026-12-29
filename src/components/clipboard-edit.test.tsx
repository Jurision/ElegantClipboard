import { invoke } from "@tauri-apps/api/core";
import { act, render, screen, fireEvent } from "@testing-library/react";
import { describe, it, expect, vi, afterEach } from "vitest";
import type { ClipboardItem } from "@/stores/clipboard";
import { finishHistoryEdit } from "@/stores/history-edit";
import { ClipboardItemCard } from "./ClipboardItemCard";
import {
  createPreviewHandoff,
  clearCachedTextPreviewContent,
  getCachedTextPreviewContent,
  setCachedTextPreviewContent,
} from "./text-preview";
import { TooltipProvider } from "./ui/tooltip";

afterEach(() => {
  vi.useRealTimers();
  vi.clearAllMocks();
});

function showCard(content_type: ClipboardItem["content_type"]) {
  const item = {
    id: 21, content_type, preview: "测试 example", created_at: "2026-01-20T05:02:01Z",
    file_paths: null, image_path: null, byte_size: 14, is_favorite: false, is_pinned: false,
  } as ClipboardItem;
  render(<TooltipProvider><ClipboardItemCard item={item} /></TooltipProvider>);
}

describe("text history", () => {
  it.each(["text", "html", "rtf", "url"] as const)("opens the editor without pasting %s", async (type) => {
    const value = "full text".repeat(50);
    vi.mocked(invoke).mockImplementation(async (name) => name === "get_clipboard_item" ? { id: 21, content_hash: "before", text_content: value } : undefined);
    showCard(type);
    fireEvent.click(screen.getByRole("button", { name: "编辑" }));
    expect(await screen.findByDisplayValue(value)).toBeInTheDocument();
    expect(invoke).not.toHaveBeenCalledWith("open_text_editor_window", { id: 21 });
    await act(async () => { await finishHistoryEdit(true); });
    expect(vi.mocked(invoke).mock.calls.some(([cmd]) => /paste|copy_to_clipboard/.test(cmd))).toBe(false);
  });

  it.each(["files", "image"] as const)("no text edit action for %s", (type) => {
    showCard(type);
    expect(screen.queryByRole("button", { name: "编辑" })).toBeNull();
  });

  it("invalidates only the edited full text", () => {
    setCachedTextPreviewContent(1, "old");
    setCachedTextPreviewContent(2, "other");
    clearCachedTextPreviewContent(1);
    expect(getCachedTextPreviewContent(1)).toBeUndefined();
    expect(getCachedTextPreviewContent(2)).toBe("other");
  });

  it("crosses the gap, stays during selection and closes after leaving both windows", () => {
    vi.useFakeTimers();
    const bridge = createPreviewHandoff();
    const close = vi.fn();
    bridge.claim(1, close);
    bridge.update(1, "card", false);
    vi.advanceTimersByTime(400);
    bridge.update(1, "preview", true);
    vi.advanceTimersByTime(5000);
    expect(close).not.toHaveBeenCalled();
    bridge.update(1, "preview", false);
    vi.advanceTimersByTime(600);
    expect(close).toHaveBeenCalledOnce();
  });

  it("ignores stale pointer events and pending timers after a rapid card switch", () => {
    vi.useFakeTimers();
    const bridge = createPreviewHandoff();
    const close = vi.fn();
    bridge.claim(1, close);
    bridge.update(1, "card", false);
    bridge.claim(2, close);
    bridge.update(1, "preview", false);
    bridge.release(1);
    vi.advanceTimersByTime(600);
    expect(close).not.toHaveBeenCalled();
    bridge.update(2, "card", false);
    bridge.update(2, "card", true);
    vi.advanceTimersByTime(600);
    expect(close).not.toHaveBeenCalled();
  });
});
