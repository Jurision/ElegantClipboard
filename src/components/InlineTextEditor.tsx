import { useEffect, useRef } from "react";
import { ArrowUndo16Regular } from "@fluentui/react-icons";
import { focusWindowImmediately } from "@/hooks/useInputFocus";
import { useTranslation } from "@/i18n";
import {
  changeHistoryText,
  composingHistoryText,
  finishHistoryEdit,
  undoRecentEdit,
  useHistoryEdit,
} from "@/stores/history-edit";

export function InlineTextEditor({ id }: { id: number }) {
  const { t } = useTranslation();
  const { text, phase, closing } = useHistoryEdit();
  const input = useRef<HTMLTextAreaElement>(null);
  const loading = phase === "loading";
  const unavailable = phase === "unavailable";
  const failed = phase === "failed";

  useEffect(() => {
    if (loading || unavailable) return;
    let active = true;
    void focusWindowImmediately().then(() => {
      const el = input.current;
      if (!active || !el || useHistoryEdit.getState().closing) return;
      el.focus({ preventScroll: true });
      el.setSelectionRange(0, 0);
      el.parentElement?.scrollIntoView?.({ block: "nearest" });
    });
    return () => { active = false; };
  }, [id, loading, unavailable]);

  useEffect(() => () => {
    // A virtualized row may be removed without a blur event.
    queueMicrotask(() => {
      if (useHistoryEdit.getState().id === id && !document.querySelector('[data-inline-edit="' + id + '"]')) {
        void finishHistoryEdit();
      }
    });
  }, [id]);

  const status = failed ? t("textEditor.failed")
    : unavailable ? t("textEditor.unavailable")
    : loading ? "…"
    : !text.trim() ? t("textEditor.emptyEdit")
    : phase === "saving" ? t("textEditor.saving")
    : phase === "saved" ? t("textEditor.autoSaved") : "";

  return (
    <div
      data-inline-edit={id}
      data-drag-ignore="true"
      className="w-full min-w-0 overflow-hidden rounded-md border border-primary/50 bg-card px-3 py-2"
      onBlur={(event) => {
        if (!event.currentTarget.contains(event.relatedTarget)) void finishHistoryEdit();
      }}
    >
      {!unavailable && (
        <textarea
          ref={input}
          aria-label={t("textEditor.title")}
          className="clipboard-content block w-full min-w-0 max-w-full field-sizing-content min-h-[3.2em] max-h-[55vh] resize-none overflow-y-auto border-0 bg-transparent p-0 leading-relaxed whitespace-pre-wrap [overflow-wrap:anywhere] focus:outline-none"
          value={text}
          readOnly={loading || closing}
          onChange={(event) => changeHistoryText(event.target.value)}
          onCompositionStart={() => composingHistoryText(true)}
          onCompositionEnd={(event) => {
            composingHistoryText(false);
            changeHistoryText(event.currentTarget.value);
          }}
        />
      )}
      <div className="mt-1 flex items-center justify-between gap-2 text-xs text-muted-foreground">
        <span role="status" className={failed || unavailable ? "text-destructive" : ""}>{status}</span>
        <button
          type="button"
          className="flex shrink-0 items-center gap-1 rounded px-2 py-1 hover:bg-accent hover:text-foreground"
          onMouseDown={(e) => e.preventDefault()}
          onClick={() => void finishHistoryEdit(true)}
        >
          <ArrowUndo16Regular />{unavailable || loading ? t("textEditor.cancel") : t("textEditor.undo")}
        </button>
      </div>
    </div>
  );
}

export function HistoryEditNotice() {
  const { t } = useTranslation();
  const notice = useHistoryEdit((s) => s.notice);
  if (!notice) return null;
  return (
    <div role="status" className="fixed bottom-14 left-1/2 z-50 flex -translate-x-1/2 items-center gap-4 rounded-lg bg-foreground px-4 py-2 text-sm whitespace-nowrap text-background shadow-md">
      {notice === "saved" ? t("textEditor.autoSaved") : t("textEditor.undoFailed")}
      {notice === "saved" && (
        <button type="button" className="font-medium underline underline-offset-4" onClick={() => void undoRecentEdit()}>
          {t("textEditor.undo")}
        </button>
      )}
    </div>
  );
}
