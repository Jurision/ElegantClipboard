import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import debounce from "lodash.debounce";
import { create } from "zustand";
import { cancelPendingFocusRestore } from "@/hooks/useInputFocus";
import { logError } from "@/lib/logger";
import { playCopySound, setupPasteSoundListeners } from "@/lib/sounds";
import { mergeCaptureItem, matchesListFilter } from "@/stores/clipboard-merge";
import { useUISettings } from "@/stores/ui-settings";

export interface ClipboardItem {
  id: number;
  content_type: "text" | "image" | "html" | "rtf" | "files" | "url";
  text_content: string | null;
  html_content: string | null;
  rtf_content: string | null;
  image_path: string | null;
  file_paths: string | null;
  content_hash: string;
  preview: string | null;
  byte_size: number;
  image_width: number | null;
  image_height: number | null;
  is_pinned: boolean;
  is_favorite: boolean;
  favorite_order: number;
  sort_order: number;
  created_at: string;
  updated_at: string;
  access_count: number;
  last_accessed_at: string | null;
  char_count: number | null;
  source_app_name: string | null;
  source_app_icon: string | null;
  /** 所属自定义分组 ID（null = 默认分组） */
  group_id: number | null;
  /** 所有文件是否存在（仅 files 类型，查询时计算） */
  files_valid?: boolean;
}

type Period = "" | "today" | "yesterday" | "week";
interface ClipboardState {
  source: string;
  period: Period;
  setFilters: (source: string, period: Period) => void;
  nextOffset: number | null;
  pendingCount: number;
  deleteError: boolean;
  undoDelete: () => void;
  items: ClipboardItem[];
  isLoading: boolean;
  searchQuery: string;
  selectedGroup: string | null;
  /** 当前选中的自定义分组 id（与 selectedGroup 互斥） */
  selectedGroupId: number | null;
  /** 当前键盘高亮索引（-1 表示无） */
  activeIndex: number;
  /** 单调计数器，丢弃过期请求 */
  _fetchId: number;
  /** 视图重置计数（滚动到顶部等） */
  _resetToken: number;

  // 操作
  fetchItems: (options?: {
    search?: string;
    content_type?: string;
    limit?: number;
    offset?: number;
    append?: boolean;
  }) => Promise<void>;
  setSearchQuery: (query: string) => void;
  setSelectedGroup: (group: string | null) => void;
  setSelectedGroupId: (groupId: number | null) => void;
  setActiveIndex: (index: number) => void;
  togglePin: (id: number) => Promise<void>;
  toggleFavorite: (id: number) => Promise<void>;
  moveItem: (fromId: number, toId: number) => Promise<void>;
  moveFavoriteItem: (fromId: number, toId: number) => Promise<void>;
  deleteItem: (id: number) => Promise<void>;
  copyToClipboard: (id: number) => Promise<void>;
  pasteContent: (id: number) => Promise<void>;
  pasteAsPlainText: (id: number) => Promise<void>;
  clearHistory: (contentType?: string | null) => Promise<void>;
  refresh: () => Promise<void>;
  /** 剪贴板捕获后增量更新列表（单条 IPC） */
  applyCaptureUpdate: (id: number) => Promise<void>;
  /** 重置视图：清除搜索、类型筛选，滚动到顶部，刷新 */
  resetView: () => Promise<void>;
  setupListener: () => Promise<() => void>;

  // 批量选择
  batchMode: boolean;
  selectedIds: Set<number>;
  lastSelectedIndex: number;
  setBatchMode: (enabled: boolean) => void;
  toggleSelect: (id: number, index: number, shiftKey: boolean) => void;
  selectAll: () => void;
  deselectAll: () => void;
  batchDelete: () => Promise<void>;
}

async function doPaste(
  get: () => ClipboardState,
  id: number,
  command: "paste_content" | "paste_content_as_plain",
) {
  try {
    cancelPendingFocusRestore();
    const { pasteCloseWindow, pasteMoveToTop } = useUISettings.getState();
    await invoke(command, { id, closeWindow: pasteCloseWindow });
    if (pasteMoveToTop) {
      invoke("bump_item_to_top", { id }).then(() => get().refresh()).catch((e) => logError("Failed to bump item to top:", e));
    }
  } catch (error) {
    logError(`Failed to ${command}:`, error);
  }
}

// Delay the destructive operation, never duplicate attachment data.
const pending = new Map<number, string>();
const deleting = new Set<number>();
let deleteTimer: ReturnType<typeof setTimeout> | undefined;
const visible = (item: ClipboardItem) => !pending.has(item.id) && !deleting.has(item.id);
function stageDelete(ids: number[]) {
  const state = useClipboardStore.getState();
  const requested = new Set(ids);
  for (const item of state.items) if (requested.has(item.id)) pending.set(item.id, item.content_hash);
  if (!pending.size) return;
  useClipboardStore.setState({ items: state.items.filter(visible), activeIndex:-1, pendingCount:pending.size,deleteError:false });
  clearTimeout(deleteTimer);
  deleteTimer=setTimeout(async () => {
    const batch=[...pending.keys()];
    const expected=[...pending.values()];
    pending.clear();
    batch.forEach(id=>deleting.add(id));
    useClipboardStore.setState({pendingCount:0});
    try {
      const count=await invoke<number>("batch_delete_clipboard_items",{ids:batch,expected});
      if(count!==batch.length) throw Error("record changed");
    } catch {
      useClipboardStore.setState({deleteError:true});
      setTimeout(()=>useClipboardStore.setState({deleteError:false}),3500);
    } finally {
      batch.forEach(id=>deleting.delete(id));
      await useClipboardStore.getState().fetchItems();
    }
  },5000);
}

export const useClipboardStore = create<ClipboardState>((set, get) => ({
  source:"", period:"",pendingCount:0,deleteError:false,
  undoDelete: () => {
    clearTimeout(deleteTimer);
    pending.clear();
    set({pendingCount:0});
    void get().fetchItems();
  },
  setFilters:(source,period)=>{
    set({source,period,selectedIds:new Set(),lastSelectedIndex:-1,_resetToken:get()._resetToken+1});
    void get().fetchItems();
  },
  items: [],
  isLoading: false,
  searchQuery: "",
  selectedGroup: null,
  selectedGroupId: null,
  activeIndex: -1,
  nextOffset:null,
  _fetchId: 0,
  _resetToken: 0,

  fetchItems: async (options = {}) => {
    const state = get();
    const search=options.search ?? (state.searchQuery || null);
    const paged=Boolean(search?.trim()) && options.limit===undefined;
    if(options.append && (!paged || state.nextOffset===null || state.isLoading)) return;
    const offset=options.append ? state.nextOffset! : options.offset ?? 0;
    const pageSize=250;
    const fetchId = state._fetchId + 1;
    set({ isLoading: true, _fetchId: fetchId });
    try {
      const group = options.content_type ?? state.selectedGroup;
      const isFavoritesView = group === "__favorites__";
      const items = await invoke<ClipboardItem[]>("get_clipboard_items", {
        search,
        ...(state.source && {source:state.source}),
        ...(state.period && {period:state.period}),
        contentType: isFavoritesView ? null : group,
        pinnedOnly: false,
        favoriteOnly: isFavoritesView,
        groupId: state.selectedGroupId,
        limit:paged ? pageSize+1 : options.limit,
        offset,
      });
      if (get()._fetchId === fetchId) {
        const existing=options.append ? get().items : [];
        const known=new Set(existing.map(item=>item.id));
        const incoming=paged ? items.slice(0,pageSize):items;
        set({
          items:[...existing,...incoming.filter(item=>visible(item)&&!known.has(item.id))],
          nextOffset:paged && items.length>pageSize ? offset+pageSize:null,
          isLoading:false,
          activeIndex:options.append ? get().activeIndex:-1
        });
      }
    } catch (error) {
      if (get()._fetchId === fetchId) {
        logError("Failed to fetch items:", error);
        set({ isLoading: false });
      }
    }
  },

  setSearchQuery: (query: string) => {
    if(query!==get().searchQuery) set({ searchQuery: query, _fetchId:get()._fetchId+1, isLoading:false,nextOffset:null });
    // 仅更新查询状态，防抖在 App.tsx 中处理
  },

  setSelectedGroup: (group: string | null) => {
    set({ selectedGroup: group, batchMode: false, selectedIds: new Set(), lastSelectedIndex: -1 });
    get().fetchItems();
  },

  setSelectedGroupId: (groupId: number | null) => {
    set({ selectedGroupId: groupId, batchMode: false, selectedIds: new Set(), lastSelectedIndex: -1 });
    invoke("set_active_group", { groupId }).catch((error) => {
      logError("Failed to persist active group:", error);
    });
    get().fetchItems();
  },

  setActiveIndex: (index: number) => {
    set({ activeIndex: index });
  },

  togglePin: async (id: number) => {
    try {
      await invoke<boolean>("toggle_pin", { id });
      // 刷新以获取正确排序（置顶优先）
      await get().refresh();
    } catch (error) {
      logError("Failed to toggle pin:", error);
    }
  },

  toggleFavorite: async (id: number) => {
    try {
      const newState = await invoke<boolean>("toggle_favorite", { id });
      // 在收藏视图中取消收藏时，需要刷新列表以移除该条目
      if (!newState && get().selectedGroup === "__favorites__") {
        await get().refresh();
      } else {
        set((state) => ({
          items: state.items.map((item) =>
            item.id === id ? { ...item, is_favorite: newState } : item
          ),
        }));
      }
    } catch (error) {
      logError("Failed to toggle favorite:", error);
    }
  },

  moveItem: async (fromId: number, toId: number) => {
    try {
      await invoke("move_clipboard_item", { fromId, toId });
      // 刷新以获取更新后的顺序
      await get().refresh();
    } catch (error) {
      logError("Failed to move item:", error);
    }
  },

  moveFavoriteItem: async (fromId: number, toId: number) => {
    try {
      await invoke("move_favorite_clipboard_item", { fromId, toId });
      await get().refresh();
    } catch (error) {
      logError("Failed to move favorite item:", error);
    }
  },

  deleteItem: async (id: number) => { stageDelete([id]); },

  copyToClipboard: async (id: number) => {
    try {
      await invoke("copy_to_clipboard", { id });
    } catch (error) {
      logError("Failed to copy to clipboard:", error);
    }
  },

  pasteContent: async (id: number) => {
    await doPaste(get, id, "paste_content");
  },

  pasteAsPlainText: async (id: number) => {
    await doPaste(get, id, "paste_content_as_plain");
  },

  // contentType=null 时后端 Option<String> 为 None，清除所有类型（正确行为）
  clearHistory: async (contentType = null) => {
    try {
      await invoke<number>("clear_history", {
        groupId: get().selectedGroupId,
        contentType,
      });
      await get().refresh();
    } catch (error) {
      logError("Failed to clear history:", error);
    }
  },

  refresh: async () => {
    await get().fetchItems();
  },

  applyCaptureUpdate: async (id: number) => {
    const state = get();
    if (state.searchQuery || state.period || state.source) {
      await get().fetchItems();
      return;
    }

    try {
      const item = await invoke<ClipboardItem | null>("get_clipboard_item", { id });
      if (!item || !visible(item) || get()._fetchId !== state._fetchId) {
        return;
      }
      if (!matchesListFilter(item, state.selectedGroup, state.selectedGroupId)) {
        return;
      }
      set((s) => ({
        items: mergeCaptureItem(s.items, item),
        activeIndex: -1,
      }));
    } catch (error) {
      logError("Failed to apply capture update:", error);
      await get().fetchItems();
    }
  },

  resetView: async () => {
    // 仅重置搜索和类型筛选，保留分组选择
    set((state) => ({
      searchQuery: "",source:"",period:"",
      selectedGroup: null,
      batchMode: false,
      selectedIds: new Set(),
      lastSelectedIndex: -1,
      _resetToken: state._resetToken + 1,
    }));
    await get().fetchItems({ search: "" });
  },

  setupListener: async () => {
    const unlistenPasteSound = await setupPasteSoundListeners();

    // 防抖合并快速连续的剪贴板变化事件，避免 IPC 风暴
    const captures = new Set<number>();
    const debouncedCaptureUpdate = debounce(async () => {
      const ids = [...captures];
      captures.clear();
      if(ids.length===1) await get().applyCaptureUpdate(ids[0]);
      else await get().fetchItems();
      playCopySound("after_success");
    }, 50, { leading: false, trailing: true });

    const unlisten = await listen<number>("clipboard-updated", (event) => {
      const id = event.payload;
      if (typeof id !== "number" || !Number.isFinite(id)) {
        return;
      }
      playCopySound("immediate");
      captures.add(id);
      void debouncedCaptureUpdate();
    });
    return () => {
      debouncedCaptureUpdate.cancel();
      unlistenPasteSound();
      unlisten();
    };
  },

  // 批量选择
  batchMode: false,
  selectedIds: new Set<number>(),
  lastSelectedIndex: -1,

  setBatchMode: (enabled) => {
    set({ batchMode: enabled, selectedIds: new Set(), lastSelectedIndex: -1 });
  },

  toggleSelect: (id, index, shiftKey) => {
    const { selectedIds, lastSelectedIndex, items } = get();
    const next = new Set(selectedIds);

    if (shiftKey && lastSelectedIndex >= 0) {
      const from = Math.min(lastSelectedIndex, index);
      const to = Math.max(lastSelectedIndex, index);
      for (let i = from; i <= to; i++) {
        if (items[i]) next.add(items[i].id);
      }
    } else {
      if (next.has(id)) next.delete(id);
      else next.add(id);
    }
    set({ selectedIds: next, lastSelectedIndex: index });
  },

  selectAll: () => {
    const ids = new Set(get().items.map((item) => item.id));
    set({ selectedIds: ids });
  },

  deselectAll: () => {
    set({ selectedIds: new Set() });
  },

  batchDelete: async () => {
    const { selectedIds } = get();
    if (selectedIds.size === 0) return;
    stageDelete([...selectedIds]);
    set({ selectedIds: new Set(), batchMode: false, lastSelectedIndex: -1 });
  },
}));

