import { useState, useEffect, useCallback, useMemo, useRef } from "react";
import { Translate16Regular, Copy16Regular } from "@fluentui/react-icons";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { WindowTitleBar } from "@/components/WindowTitleBar";
import { useTranslation } from "@/i18n";
import { logError } from "@/lib/logger";
import { initTheme } from "@/lib/theme-applier";
import { getConfiguredProviderOptions, translateText } from "@/lib/translate";
import { cn } from "@/lib/utils";
import { useTranslateSettings, type TranslateProvider } from "@/stores/translate-settings";

function resolveConfiguredProvider(): TranslateProvider {
  const settings = useTranslateSettings.getState();
  const options = getConfiguredProviderOptions(settings);
  return options.some((option) => option.value === settings.provider)
    ? settings.provider
    : options[0]?.value ?? "microsoft";
}

export function TranslateResult() {
  const { t } = useTranslation();
  const [text, setText] = useState("");
  const [themeReady, setThemeReady] = useState(false);
  const [copied, setCopied] = useState(false);
  const [translating, setTranslating] = useState(false);
  const [translatedText, setTranslatedText] = useState("");
  const [translateError, setTranslateError] = useState("");
  const [translatedCopied, setTranslatedCopied] = useState(false);
  const [isPinned, setIsPinned] = useState(false);

  const recordTranslation = useTranslateSettings((s) => s.recordTranslation);
  const selectedProvider = useTranslateSettings((s) => s.provider);
  const setProvider = useTranslateSettings((s) => s.setProvider);
  const googleApiKey = useTranslateSettings((s) => s.googleApiKey);
  const baiduAppId = useTranslateSettings((s) => s.baiduAppId);
  const baiduSecretKey = useTranslateSettings((s) => s.baiduSecretKey);
  const youdaoAppKey = useTranslateSettings((s) => s.youdaoAppKey);
  const youdaoAppSecret = useTranslateSettings((s) => s.youdaoAppSecret);
  const deeplxEndpoint = useTranslateSettings((s) => s.deeplxEndpoint);
  const openaiApiKey = useTranslateSettings((s) => s.openaiApiKey);
  const translateLoaded = useTranslateSettings((s) => s.loaded);
  const requestIdRef = useRef(0);
  const providerOptions = useMemo(() => getConfiguredProviderOptions({
    googleApiKey,
    baiduAppId,
    baiduSecretKey,
    youdaoAppKey,
    youdaoAppSecret,
    deeplxEndpoint,
    openaiApiKey,
  }), [
    googleApiKey,
    baiduAppId,
    baiduSecretKey,
    youdaoAppKey,
    youdaoAppSecret,
    deeplxEndpoint,
    openaiApiKey,
  ]);

  useEffect(() => {
    if (!translateLoaded || providerOptions.some((option) => option.value === selectedProvider)) {
      return;
    }
    const fallback = providerOptions[0]?.value;
    if (fallback) setProvider(fallback);
  }, [providerOptions, selectedProvider, setProvider, translateLoaded]);

  useEffect(() => {
    if (!translateLoaded) useTranslateSettings.getState().loadSettings();
  }, [translateLoaded]);

  useEffect(() => {
    void initTheme();
    setThemeReady(true);
  }, []);

  const doTranslate = useCallback(async (sourceText: string, provider?: TranslateProvider, refresh=false) => {
    if (!sourceText.trim()) return;
    const reqId = ++requestIdRef.current;
    setTranslating(true);
    setTranslateError("");
    try {
      const result = await translateText(sourceText, provider, refresh);
      if (reqId !== requestIdRef.current) return; // 过期请求，丢弃结果
      setTranslatedText(result);
    } catch (error) {
      if (reqId !== requestIdRef.current) return;
      setTranslateError(String(error));
    } finally {
      if (reqId === requestIdRef.current) setTranslating(false);
    }
  }, []);

  const handleProviderChange = useCallback((value: string) => {
    const provider = value as TranslateProvider;
    setProvider(provider);
    void doTranslate(text, provider);
  }, [doTranslate, setProvider, text]);

  useEffect(() => {
    invoke<boolean>("is_translate_window_pinned")
      .then(setIsPinned)
      .catch((error) => logError("Failed to load translate pin state:", error));
  }, []);

  useEffect(() => {
    const load = async () => {
      if (!useTranslateSettings.getState().loaded) {
        await useTranslateSettings.getState().loadSettings();
      }
      try {
        const pending = await invoke<string>("get_pending_translate_text");
        if (pending) {
          const provider = resolveConfiguredProvider();
          if (provider !== useTranslateSettings.getState().provider) {
            useTranslateSettings.getState().setProvider(provider);
          }
          setText(pending);
          doTranslate(pending, provider);
        }
      } catch (e) {
        console.error("获取待翻译文本失败:", e);
      }
    };
    load();
  }, [doTranslate]);

  useEffect(() => {
    const unlisten = listen<string>("translate-result-update", (event) => {
      setText(event.payload);
      setTranslatedText("");
      setTranslateError("");
      setIsPinned(false);
      invoke("set_translate_window_pinned", { pinned: false }).catch((error) => {
        logError("Failed to reset translate pin state:", error);
      });
      const provider = resolveConfiguredProvider();
      if (provider !== useTranslateSettings.getState().provider) {
        useTranslateSettings.getState().setProvider(provider);
      }
      doTranslate(event.payload, provider);
    });
    return () => { unlisten.then((fn) => fn()); };
  }, [doTranslate]);

  useEffect(() => {
    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape" && !isPinned) {
        getCurrentWindow().close();
      }
    };
    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [isPinned]);

  const togglePinned = useCallback(async () => {
    const next = !isPinned;
    try {
      await invoke("set_translate_window_pinned", { pinned: next });
      setIsPinned(next);
    } catch (error) {
      logError("Failed to toggle translate pin state:", error);
    }
  }, [isPinned]);

  const handleCopy = useCallback(async () => {
    try {
      await invoke("write_text_to_clipboard", { text, record: false });
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    } catch (error) { logError("复制失败:", error); }
  }, [text]);

  const handleCopyTranslation = useCallback(async () => {
    try {
      await invoke("write_text_to_clipboard", { text: translatedText, record: recordTranslation });
      setTranslatedCopied(true);
      setTimeout(() => setTranslatedCopied(false), 1500);
    } catch (error) { logError("复制翻译结果失败:", error); }
  }, [translatedText, recordTranslation]);

  return (
    <div className={cn("h-screen flex flex-col bg-page-shell overflow-hidden p-3 gap-3", !themeReady ? "opacity-0 **:transition-none!" : "opacity-100")}>
      <WindowTitleBar
        icon={<Translate16Regular className="w-5 h-5 text-muted-foreground" />}
        title={t("translateResult.title")}
        pinControl={{
          pinned: isPinned,
          onToggle: togglePinned,
          pinLabel: t("toolbar.pinWindow"),
          unpinLabel: t("toolbar.unpinWindow"),
        }}
      />

      {/* 原文 */}
      <Card className="flex-1 overflow-hidden flex flex-col min-h-0">
        <div className="flex items-center justify-between px-4 pt-3 pb-1">
          <span className="text-xs font-medium text-muted-foreground">{t("translateResult.original")}</span>
          <Button variant="ghost" size="sm" className="h-6 px-2 text-xs" onClick={handleCopy}>
            <Copy16Regular className="w-3 h-3 mr-1" />
            {copied ? t("translateResult.copied") : t("translateResult.copy")}
          </Button>
        </div>
        <textarea
          value={text}
          readOnly
          className="flex-1 w-full resize-none border-0 bg-transparent px-4 pb-3 text-sm leading-relaxed ui-font focus:outline-none placeholder:text-muted-foreground"
          placeholder={t("translateResult.waitingText")}
          spellCheck={false}
        />
      </Card>

      {/* 翻译结果 */}
      <Card className="flex-1 overflow-hidden flex flex-col min-h-0">
        <div className="flex items-center justify-between gap-2 px-4 pt-3 pb-1">
          <div className="flex min-w-0 items-center gap-2">
            <span className="shrink-0 text-xs font-medium text-muted-foreground">
              {translating ? t("translateResult.translating") : t("translateResult.result")}
            </span>
            <Select value={selectedProvider} onValueChange={handleProviderChange} disabled={translating}>
              <SelectTrigger
                className="h-7 w-[132px] min-w-0 text-xs"
                aria-label={t("translateResult.provider")}
              >
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {providerOptions.map((option) => (
                  <SelectItem key={option.value} value={option.value}>{option.label}</SelectItem>
                ))}
              </SelectContent>
            </Select>
          </div>
          {translatedText && (
            <Button variant="ghost" size="sm" className="h-6 shrink-0 px-2 text-xs" onClick={handleCopyTranslation}>
              <Copy16Regular className="w-3 h-3 mr-1" />
              {translatedCopied ? t("translateResult.copied") : t("translateResult.copy")}
            </Button>
          )}
        </div>
        <textarea
          value={translatedText}
          onChange={(event) => setTranslatedText(event.target.value)}
          disabled={translating}
          className="flex-1 min-h-0 w-full resize-none border-0 bg-transparent px-4 pb-3 text-sm leading-relaxed ui-font focus:outline-none disabled:cursor-wait disabled:opacity-70 placeholder:text-muted-foreground"
          placeholder={translating ? t("translateResult.translatingProgress") : t("translateResult.editablePlaceholder")}
          aria-label={t("translateResult.editableResult")}
          spellCheck={false}
        />
        {translateError && <p className="shrink-0 px-4 pb-2 text-sm text-destructive">{translateError}</p>}
        <div className="shrink-0 flex items-center justify-between px-4 py-2 border-t">
          <span className="text-xs text-muted-foreground">{t("translateResult.charCount", { count: text.length })}</span>
          <Button
            variant="ghost"
            size="sm"
            className="h-7 px-2 text-xs text-primary hover:text-primary hover:bg-primary-subtle"
            onClick={() => doTranslate(text, undefined, true)}
            disabled={translating || !text.trim()}
          >
            <Translate16Regular className="w-3.5 h-3.5" />
            {translating ? t("translateResult.translating") : translateError ? "重试" : t("translateResult.retranslate")}
          </Button>
        </div>
      </Card>
    </div>
  );
}
