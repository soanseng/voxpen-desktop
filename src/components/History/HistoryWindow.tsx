import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import type { TranscriptionEntry } from "../../types/history";
import { save } from "@tauri-apps/plugin-dialog";
import {
  deleteHistoryEntry,
  exportHistory,
  getHistory,
  retryTranscription,
  searchHistory,
  writeTextFile,
} from "../../lib/tauri";
import type { HistoryExportFormat } from "../../lib/tauri";
import HistoryList from "./HistoryList";

const PAGE_SIZE = 50;

export default function HistoryWindow() {
  const { t } = useTranslation();
  const [entries, setEntries] = useState<TranscriptionEntry[]>([]);
  const [query, setQuery] = useState("");
  const [loading, setLoading] = useState(true);
  const debounceTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const [exportStatus, setExportStatus] = useState<"idle" | "exporting" | "done" | "error">(
    "idle",
  );

  const fetchEntries = useCallback(async (searchQuery: string) => {
    setLoading(true);
    try {
      const result =
        searchQuery.trim().length > 0
          ? await searchHistory(searchQuery.trim(), PAGE_SIZE, 0)
          : await getHistory(PAGE_SIZE, 0);
      setEntries(result);
    } catch {
      // Tauri backend not available (e.g. during dev), show empty
      setEntries([]);
    } finally {
      setLoading(false);
    }
  }, []);

  // Initial load
  useEffect(() => {
    fetchEntries("");
  }, [fetchEntries]);

  function handleSearchChange(value: string) {
    setQuery(value);

    if (debounceTimer.current !== null) {
      clearTimeout(debounceTimer.current);
    }

    debounceTimer.current = setTimeout(() => {
      debounceTimer.current = null;
      fetchEntries(value);
    }, 300);
  }

  async function handleDelete(id: string) {
    try {
      await deleteHistoryEntry(id);
      setEntries((prev) => prev.filter((e) => e.id !== id));
    } catch {
      // Delete failed silently
    }
  }

  async function handleRetry(id: string) {
    try {
      const updated = await retryTranscription(id);
      setEntries((prev) => prev.map((entry) => (entry.id === id ? updated : entry)));
    } catch (error) {
      await fetchEntries(query);
      throw error;
    }
  }

  async function handleExport(format: HistoryExportFormat) {
    setExportStatus("exporting");
    try {
      const filePath = await save({
        defaultPath: `voxpen-history.${format}`,
        filters: [{ name: format.toUpperCase(), extensions: [format] }],
      });
      if (!filePath) {
        setExportStatus("idle");
        return;
      }
      const content = await exportHistory(format);
      await writeTextFile(filePath, content);
      setExportStatus("done");
    } catch {
      setExportStatus("error");
    }
    setTimeout(() => setExportStatus("idle"), 2000);
  }

  const exportButtonClass =
    "rounded-lg border border-gray-300 bg-white px-3 py-1.5 text-xs font-medium " +
    "text-gray-700 hover:bg-gray-50 disabled:opacity-50 " +
    "dark:border-gray-600 dark:bg-gray-800 dark:text-gray-200 dark:hover:bg-gray-700";

  return (
    <div className="space-y-6">
      <div className="flex items-start justify-between gap-4">
        <div>
          <h2 className="text-lg font-semibold text-gray-900 dark:text-gray-100">
            {t("history")}
          </h2>
          <p className="mt-1 text-sm text-gray-500 dark:text-gray-400">
            {t("historyDescription")}
          </p>
        </div>
        <div className="flex shrink-0 items-center gap-2">
          {exportStatus === "done" && (
            <span className="text-xs text-green-600 dark:text-green-400">
              {t("historyExported")}
            </span>
          )}
          {exportStatus === "error" && (
            <span className="text-xs text-red-600 dark:text-red-400">
              {t("historyExportFailed")}
            </span>
          )}
          <button
            type="button"
            disabled={exportStatus === "exporting"}
            onClick={() => handleExport("json")}
            className={exportButtonClass}
          >
            {t("historyExportJson")}
          </button>
          <button
            type="button"
            disabled={exportStatus === "exporting"}
            onClick={() => handleExport("txt")}
            className={exportButtonClass}
          >
            {t("historyExportTxt")}
          </button>
        </div>
      </div>

      {/* Search bar */}
      <div className="relative">
        <svg
          className="absolute left-3 top-1/2 h-4 w-4 -translate-y-1/2 text-gray-400 dark:text-gray-500"
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth={2}
        >
          <path
            strokeLinecap="round"
            strokeLinejoin="round"
            d="M21 21l-5.197-5.197m0 0A7.5 7.5 0 105.196 5.196a7.5 7.5 0 0010.607 10.607z"
          />
        </svg>
        <input
          type="text"
          value={query}
          onChange={(e) => handleSearchChange(e.target.value)}
          placeholder={t("search")}
          className={
            "w-full rounded-lg border border-gray-300 bg-white py-2 pl-10 pr-4 text-sm " +
            "text-gray-900 placeholder:text-gray-400 " +
            "focus:border-blue-500 focus:outline-none focus:ring-1 focus:ring-blue-500 " +
            "dark:border-gray-600 dark:bg-gray-800 dark:text-gray-100 dark:placeholder:text-gray-500"
          }
        />
      </div>

      {/* Content */}
      {loading ? (
        <div className="flex items-center justify-center py-12">
          <svg
            className="h-5 w-5 animate-spin text-gray-400"
            viewBox="0 0 24 24"
            fill="none"
          >
            <circle
              className="opacity-25"
              cx="12"
              cy="12"
              r="10"
              stroke="currentColor"
              strokeWidth="4"
            />
            <path
              className="opacity-75"
              fill="currentColor"
              d="M4 12a8 8 0 018-8V0C5.373 0 0 5.373 0 12h4z"
            />
          </svg>
        </div>
      ) : (
        <HistoryList entries={entries} onDelete={handleDelete} onRetry={handleRetry} />
      )}
    </div>
  );
}
