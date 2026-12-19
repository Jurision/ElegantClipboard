import { invoke } from "@tauri-apps/api/core";
import { fireEvent, render, screen, within, waitFor } from "@testing-library/react";
import { describe, it, expect, vi, beforeEach } from "vitest";
import { TooltipProvider } from "@/components/ui/tooltip";
import { t } from "@/i18n";
import { DataTab } from "./DataTab";

function open(mode: "import" | "export") {
  const name = t(mode === "export" ? "settings.data.exportData" : "settings.data.importData");
  fireEvent.click(screen.getByRole("button", { name }));
  const dialog = within(screen.getByRole("dialog"));
  return {
    input: dialog.getByLabelText(t("settings.data.backupPassword")),
    go: dialog.getByRole("button", { name }),
  };
}

describe("encrypted local backups", () => {
  beforeEach(() => {
    vi.mocked(invoke).mockClear();
    render(<TooltipProvider><DataTab settings={{ data_path: "", max_history_count: 1000,
      max_content_size_kb: 1024, max_image_size_kb: 4096, auto_cleanup_days: 0,
      media_cleanup_days: 0 }} onSettingsChange={vi.fn()} /></TooltipProvider>);
  });

  it("requires matching long passwords and clears input on cancel", () => {
    const { input, go } = open("export");
    const confirm = screen.getByLabelText(t("settings.data.confirmPassword"));
    expect(input).toHaveAttribute("type", "password");
    expect(go).toBeDisabled();
    fireEvent.change(input, { target: { value: "short" } });
    fireEvent.change(confirm, { target: { value: "short" } });
    expect(go).toBeDisabled();
    fireEvent.change(input, { target: { value: crypto.randomUUID() } });
    expect(go).toBeDisabled();
    fireEvent.keyDown(document, { key: "Escape" });
    expect(open("export").input).toHaveValue("");
    expect(vi.mocked(invoke).mock.calls.some(([name]) => name === "export_data")).toBe(false);
  });

  it("sends the password only to export and forgets it", async () => {
    const password = crypto.randomUUID();
    const { input, go } = open("export");
    fireEvent.change(input, { target: { value: password } });
    fireEvent.change(screen.getByLabelText(t("settings.data.confirmPassword")), { target: { value: password } });
    fireEvent.click(go);
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("export_data", { password }));
    expect(JSON.stringify(localStorage) + JSON.stringify(sessionStorage)).not.toContain(password);
    expect(open("import").input).toHaveValue("");
  });

  it("accepts a blank password for a legacy backup and restarts only on success", async () => {
    const { go } = open("import");
    fireEvent.click(go);
    await waitFor(() => expect(invoke).toHaveBeenCalledWith("restart_app"));
    expect(invoke).toHaveBeenCalledWith("import_data", { password: "" });
  });

  it("never restarts when authentication fails", async () => {
    const { input, go } = open("import");
    fireEvent.change(input, { target: { value: crypto.randomUUID() } });
    vi.mocked(invoke).mockRejectedValueOnce(new Error("authentication rejected"));
    fireEvent.click(go);
    await screen.findByText(/authentication rejected/);
    expect(invoke).not.toHaveBeenCalledWith("restart_app");
  });
});