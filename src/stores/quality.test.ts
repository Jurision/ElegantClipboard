import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { it, beforeEach, afterEach, expect, vi } from "vitest";
import { useClipboardStore as store, type ClipboardItem } from "./clipboard";
vi.mock("@/lib/sounds",()=>({playCopySound:vi.fn(),setupPasteSoundListeners:async()=>()=>{}}));
const rows=Array.from({length:251},(_,i)=>({id:i+1,content_hash:String(i+1)} as ClipboardItem));
const api=vi.mocked(invoke);
beforeEach(()=>{
  vi.useFakeTimers();
  api.mockReset().mockResolvedValue(rows);
  store.setState({...store.getInitialState(), items:rows});
});
afterEach(()=>{vi.useRealTimers()});
it("undo cancels the whole pending batch",async()=>{
  await store.getState().deleteItem(1);
  store.setState({selectedIds:new Set([2,3])});
  await store.getState().batchDelete();
  expect(store.getState().pendingCount).toBe(3);
  await vi.advanceTimersByTimeAsync(4999);
  store.getState().undoDelete();
  await vi.advanceTimersByTimeAsync(10);
  expect(api).toHaveBeenCalledTimes(1);
  expect(store.getState().items).toHaveLength(251);
});
it("delays guarded deletion by five seconds",async()=>{
  api.mockResolvedValueOnce(1).mockResolvedValueOnce(rows.slice(1));
  await store.getState().deleteItem(1);
  expect(api).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(5000);
  expect(api).toHaveBeenCalledWith("batch_delete_clipboard_items",{ids:[1],expected:["1"]});
  expect(store.getState().items[0].id).toBe(2);
});
it("filters and pages search results without duplicates",async()=>{
  store.getState().setSearchQuery("包装 price");
  store.getState().setFilters("sample","week");
  await vi.advanceTimersByTimeAsync(1);
  expect(api).toHaveBeenCalledWith("get_clipboard_items",expect.objectContaining({source:"sample",period:"week",limit:251}));
  expect(store.getState().items).toHaveLength(250);
  api.mockResolvedValueOnce(rows.slice(249));
  await store.getState().fetchItems({append:true});
  expect(store.getState().items).toHaveLength(251);
  expect(store.getState().nextOffset).toBeNull();
});
it("refreshes all distinct ids after burst",async()=>{
  const stop=await store.getState().setupListener();
  const handler=vi.mocked(listen).mock.calls.find(([name])=>name==="clipboard-updated")![1];
  for(const payload of [1,2,3,3])handler({event:"clipboard-updated",id:1,payload});
  await vi.advanceTimersByTimeAsync(60);
  expect(api).toHaveBeenCalledTimes(1);
  expect(api.mock.calls[0][0]).toBe("get_clipboard_items");
  stop();
});
