import { invoke } from "@tauri-apps/api/core";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useClipboardStore } from "./clipboard";
import {
  changeHistoryText,
  composingHistoryText,
  dismissEditNotice,
  finishHistoryEdit,
  handleEditEscape,
  startHistoryEdit,
  undoRecentEdit,
  useHistoryEdit,
} from "./history-edit";

const refresh = useClipboardStore.getState().refresh;
const writes = () => vi.mocked(invoke).mock.calls.filter(([name]) => name === "edit_history_text");
const original = "测试".repeat(200);
const open = async () => {
  vi.mocked(invoke).mockResolvedValueOnce({ id: 8, text_content: original, content_hash: "before" });
  await startHistoryEdit(8);
};

describe("inline history edits", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    useClipboardStore.setState({ refresh: vi.fn().mockResolvedValue(undefined) });
    vi.mocked(invoke).mockResolvedValue("after");
  });

  afterEach(async () => {
    await finishHistoryEdit(true);
    dismissEditNotice();
    useClipboardStore.setState({ refresh });
    vi.resetAllMocks();
    vi.useRealTimers();
  });

  it("debounces committed changes and restores a single original after multiple saves", async () => {
    await open();
    expect(useHistoryEdit.getState().text).toEqual(original);
    changeHistoryText("一");
    await vi.advanceTimersByTimeAsync(599);
    changeHistoryText("二");
    await vi.advanceTimersByTimeAsync(599);
    expect(writes()).toHaveLength(0);
    await vi.advanceTimersByTimeAsync(1);
    expect(writes()[0][1]).toMatchObject({ id: 8, expectedHash: "before", newText: "二" });
    changeHistoryText("三");
    await finishHistoryEdit();
    expect(writes()[1][1]).toMatchObject({ expectedHash: "after", newText: "三" });
    expect(useHistoryEdit.getState().notice).toBe("saved");
    await undoRecentEdit();
    expect(writes()[2][1]).toMatchObject({ expectedHash: "after", newText: null });
    expect(useClipboardStore.getState().refresh).toHaveBeenCalledTimes(2);
  });

  it("waits for an in-flight save before undo, with no late timer writing over it", async () => {
    await open();
    let done!: (v: string) => void;
    vi.mocked(invoke).mockImplementationOnce(() => new Promise<string>((resolve) => { done = resolve; }));
    changeHistoryText("one");
    await vi.advanceTimersByTimeAsync(600);
    changeHistoryText("two");
    const finish = finishHistoryEdit(true);
    expect(writes()).toHaveLength(1);
    done("first");
    await finish;
    await vi.advanceTimersByTimeAsync(700);
    expect(writes()).toHaveLength(2);
    expect(writes()[1][1]).toMatchObject({ expectedHash: "first", newText: null });
  });

  it("does not submit uncommitted IME text, blank text or escaped drafts", async () => {
    await open();
    composingHistoryText(true);
    changeHistoryText("ni");
    await vi.advanceTimersByTimeAsync(750);
    expect(handleEditEscape()).toBe(true);
    expect(useHistoryEdit.getState().id).toBe(8);
    composingHistoryText(false);
    changeHistoryText("你");
    handleEditEscape();
    await finishHistoryEdit();
    await open();
    changeHistoryText("  \n ");
    await vi.advanceTimersByTimeAsync(750);
    await finishHistoryEdit();
    expect(writes()).toHaveLength(0);
    expect(useHistoryEdit.getState().notice).toBeNull();
  });

  it("keeps the draft if the record changed and offers no false success", async () => {
    await open();
    vi.mocked(invoke).mockRejectedValueOnce(new Error("conflict"));
    changeHistoryText("new");
    expect(await finishHistoryEdit()).toBe(false);
    expect(useHistoryEdit.getState()).toMatchObject({ phase: "failed", closing: false, text: "new" });
    await finishHistoryEdit(true);
    expect(writes()).toHaveLength(1);
  });

  it("expires undo and discards the temporary snapshot", async () => {
    await open();
    changeHistoryText("changed");
    await finishHistoryEdit();
    await vi.advanceTimersByTimeAsync(6500);
    await undoRecentEdit();
    expect(useHistoryEdit.getState().notice).toBeNull();
    expect(writes()).toHaveLength(1);
    expect(invoke).toHaveBeenCalledWith("forget_history_edit", expect.anything());
  });
});
