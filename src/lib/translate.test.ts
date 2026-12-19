import { invoke } from "@tauri-apps/api/core";
import { describe, it, expect, vi, beforeEach } from "vitest";
import {
  getConfiguredProviderOptions,
  getLanguages,
  getProviderOptions,
  translateText,
} from "./translate";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn((command: string, args?: Record<string, unknown>) => {
    if (command === "translate_text") {
      return Promise.resolve("Translated text");
    }
    return Promise.resolve();
  }),
}));

vi.mock("@/i18n", () => ({
  t: (key: string, params?: Record<string, string>) => {
    if (params) {
      return Object.entries(params).reduce((acc, [k, v]) => acc.replace(`{{${k}}}`, v), key);
    }
    return key;
  },
}));

vi.mock("@/lib/logger", () => ({
  logError: vi.fn(),
}));

const mockGetState = vi.fn().mockReturnValue({
  enabled: true,
  languageMode: "auto",
  sourceLanguage: null,
  targetLanguage: null,
  provider: "microsoft",
  proxyMode: false,
  proxyUrl: "",
  deeplxEndpoint: "",
  googleApiKey: "",
  baiduAppId: "",
  baiduSecretKey: "",
  youdaoAppKey: "",
  youdaoAppSecret: "",
  openaiEndpoint: "",
  openaiApiKey: "",
  openaiModel: "",
});

vi.mock("@/stores/translate-settings", () => ({
  useTranslateSettings: {
    getState: (...args: unknown[]) => mockGetState(...args),
  },
}));

describe("translate", () => {
  describe("getLanguages", () => {
    it("has 13 languages", () => {
      expect(getLanguages()).toHaveLength(13);
    });

    it("has Chinese", () => {
      expect(getLanguages().find((l) => l.value === "zh")).toBeDefined();
    });

    it("has English", () => {
      expect(getLanguages().find((l) => l.value === "en")).toBeDefined();
    });
  });

  describe("getProviderOptions", () => {
    it("has 7 providers", () => {
      expect(getProviderOptions()).toHaveLength(7);
    });

    it("has Microsoft provider", () => {
      expect(getProviderOptions().find((p) => p.value === "microsoft")).toBeDefined();
    });

    it("has OpenAI provider", () => {
      expect(getProviderOptions().find((p) => p.value === "openai")).toBeDefined();
    });

    it("has Youdao provider", () => {
      expect(getProviderOptions().find((p) => p.value === "youdao")).toBeDefined();
    });
  });

  describe("translateText", () => {
    beforeEach(() => {
      vi.mocked(invoke).mockClear();
      mockGetState.mockReturnValue({
        enabled: true,
        languageMode: "auto",
        sourceLanguage: null,
        targetLanguage: null,
        provider: "microsoft",
        proxyMode: false,
        proxyUrl: "",
        deeplxEndpoint: "",
        googleApiKey: "",
        baiduAppId: "",
        baiduSecretKey: "",
        youdaoAppKey: "",
        youdaoAppSecret: "",
        openaiEndpoint: "",
        openaiApiKey: "",
        openaiModel: "",
      });
    });

    it("translates text successfully", async () => {
      const result = await translateText("Hello");
      expect(result).toBe("Translated text");
    });

    it("throws when disabled", async () => {
      mockGetState.mockReturnValue({
        ...mockGetState(),
        enabled: false,
      });
      await expect(translateText("Hello")).rejects.toThrow("translate.errors.FEATURE_DISABLED");
    });

    it("uses manual language mode", async () => {
      mockGetState.mockReturnValue({
        ...mockGetState(),
        languageMode: "manual",
        sourceLanguage: "en",
        targetLanguage: "zh",
      });
      const result = await translateText("Hello");
      expect(result).toBe("Translated text");
    });

    it("uses an explicit provider override", async () => {
      await translateText("Hello", "openai");
      expect(invoke).toHaveBeenCalledWith(
        "translate_text",
        expect.objectContaining({ provider: "openai" }),
      );
    });
  });

  describe("getConfiguredProviderOptions", () => {
    it("always includes providers that need no API configuration", () => {
      const options = getConfiguredProviderOptions({
        googleApiKey: "",
        baiduAppId: "",
        baiduSecretKey: "",
        youdaoAppKey: "",
        youdaoAppSecret: "",
        deeplxEndpoint: "",
        openaiApiKey: "",
      });
      expect(options.map((option) => option.value)).toEqual(["microsoft", "google_free"]);
    });

    it("only includes API providers with complete required configuration", () => {
      const options = getConfiguredProviderOptions({
        googleApiKey: "google-key",
        baiduAppId: "baidu-id",
        baiduSecretKey: "",
        youdaoAppKey: "youdao-key",
        youdaoAppSecret: "youdao-secret",
        deeplxEndpoint: "https://deeplx.example.com",
        openaiApiKey: "openai-key",
      });
      expect(options.map((option) => option.value)).toEqual([
        "microsoft",
        "google_free",
        "google_api",
        "youdao",
        "deeplx",
        "openai",
      ]);
    });
  });
});
