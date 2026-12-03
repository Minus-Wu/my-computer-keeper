import { useCallback, useEffect, useState } from 'react';
import { Database, RefreshCw, Sparkles, Trash2 } from 'lucide-react';
import { keeperApi } from '../lib/bridge';
import type { DockerDiskUsageReport, DockerPruneMode } from '../types/keeper';
import type { TranslateParams } from '../i18n';

interface Props {
  compact?: boolean;
  autoLoad?: boolean;
  disabled?: boolean;
  t: (key: string, params?: TranslateParams) => string;
  tx: (message: string) => string;
  onBusyChange?: (busy: boolean) => void;
}

export function DockerCleanupPanel({
  compact = false,
  autoLoad = false,
  disabled = false,
  t,
  tx,
  onBusyChange,
}: Props) {
  const [report, setReport] = useState<DockerDiskUsageReport | null>(null);
  const [loading, setLoading] = useState(false);
  const [pruning, setPruning] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [summary, setSummary] = useState<string | null>(null);

  const inspectUsage = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const data = await keeperApi.inspectDockerDiskUsage();
      setReport(data);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    if (autoLoad) {
      void inspectUsage();
    }
  }, [autoLoad, inspectUsage]);

  useEffect(() => {
    onBusyChange?.(pruning);
  }, [pruning, onBusyChange]);

  const handlePrune = async (mode: DockerPruneMode) => {
    const confirmMessage =
      mode === 'builder'
        ? t("確定要執行建置快取清理（docker builder prune -af）嗎？將移除所有未使用的建置快取。")
        : mode === 'system'
          ? t("確定要執行一般清理（docker system prune -f）嗎？將移除已停止的容器、未使用的網路與懸空映像檔。")
          : t("確定要執行深度清理（docker system prune -af）嗎？將移除所有未被容器使用的映像檔與建置快取（不包含具名資料卷）。");
    if (!window.confirm(confirmMessage)) return;

    setPruning(true);
    setError(null);
    setSummary(null);
    try {
      const result = await keeperApi.pruneDockerData(mode);
      setSummary(
        t("Docker 空間清理完成，已釋放：{reclaimed}", {
          reclaimed: result.reclaimed_summary,
        })
      );
      if (result.updated_report) {
        setReport(result.updated_report);
      } else {
        await inspectUsage();
      }
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setPruning(false);
    }
  };

  const labelForType = (resourceType: string) => {
    switch (resourceType) {
      case 'Images':
        return t("映像檔 (Images)");
      case 'Containers':
        return t("容器 (Containers)");
      case 'Local Volumes':
        return t("資料卷 (Local Volumes)");
      case 'Build Cache':
        return t("建置快取 (Build Cache)");
      default:
        return resourceType;
    }
  };

  const isBusy = disabled || loading || pruning;

  return (
    <div
      className={`rounded-2xl border border-slate-800 bg-slate-900/60 ${
        compact ? 'p-3.5 space-y-3' : 'p-4 space-y-3.5'
      }`}
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2 text-sm font-semibold text-white">
          <Database className="w-4 h-4 text-cyan-400 shrink-0" />
          <span>{t("Docker 空間用量與清理（docker system df）")}</span>
        </div>
        <button
          type="button"
          disabled={isBusy}
          onClick={() => void inspectUsage()}
          className="px-3 py-1.5 rounded-lg bg-slate-800 hover:bg-slate-700 disabled:opacity-40 text-xs text-slate-200 flex items-center gap-1.5 cursor-pointer"
        >
          <RefreshCw className={`w-3.5 h-3.5 ${loading ? 'animate-spin text-cyan-400' : ''}`} />
          <span>{report ? t("重新整理") : t("檢查用量")}</span>
        </button>
      </div>

      {!report && !loading && !error && (
        <p className="text-xs text-slate-400">
          {t("點擊「檢查用量」即可查看 Docker 映像檔、容器、資料卷與建置快取的佔用與可回收空間；清理後再壓縮 VHDX 可實際釋放更多磁碟空間。")}
        </p>
      )}

      {loading && !report && (
        <p className="text-xs text-cyan-300 flex items-center gap-1.5">
          <RefreshCw className="w-3.5 h-3.5 animate-spin" />
          <span>{t("正在查詢 Docker 空間用量...")}</span>
        </p>
      )}

      {pruning && (
        <p className="text-xs text-amber-300 flex items-center gap-1.5">
          <RefreshCw className="w-3.5 h-3.5 animate-spin" />
          <span>{t("正在清理 Docker 空間，請稍候...")}</span>
        </p>
      )}

      {error && (
        <div className="p-2.5 rounded-xl bg-rose-950/40 border border-rose-800/60 text-xs text-rose-200 whitespace-pre-wrap break-all">
          {tx(error)}
        </div>
      )}

      {summary && (
        <div className="p-2.5 rounded-xl bg-emerald-950/40 border border-emerald-800/60 text-xs text-emerald-200">
          {summary}
        </div>
      )}

      {report && report.items.length > 0 && (
        <>
          <div className="border border-slate-800 rounded-xl overflow-hidden bg-slate-950/70">
            <table className="w-full text-left text-xs">
              <thead>
                <tr className="bg-slate-900 border-b border-slate-800 text-slate-400">
                  <th className="py-2 px-3 font-medium">{t("資源類型")}</th>
                  <th className="py-2 px-3 font-medium text-right">{t("總數 / 使用中")}</th>
                  <th className="py-2 px-3 font-medium text-right">{t("已佔用大小")}</th>
                  <th className="py-2 px-3 font-medium text-right">{t("可回收空間")}</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-slate-800/60">
                {report.items.map((item) => (
                  <tr key={item.resource_type} className="text-slate-200">
                    <td className="py-2 px-3 font-medium">{labelForType(item.resource_type)}</td>
                    <td className="py-2 px-3 text-right font-mono text-slate-300">
                      {item.total_count} / {item.active_count}
                    </td>
                    <td className="py-2 px-3 text-right font-mono text-cyan-300">{item.size}</td>
                    <td className="py-2 px-3 text-right font-mono text-amber-300">
                      {item.reclaimable}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>

          <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
            <span className="text-[11px] text-slate-400">
              {t("清理作業將移除未使用的 Docker 快取或映像檔（不會刪除具名資料卷）。")}
            </span>
            <div className="flex flex-wrap gap-2">
              <button
                type="button"
                disabled={isBusy}
                onClick={() => void handlePrune('builder')}
                className="px-3 py-1.5 rounded-lg bg-cyan-500/20 border border-cyan-500/40 text-cyan-200 hover:bg-cyan-500/30 disabled:opacity-40 text-xs font-medium flex items-center gap-1.5 cursor-pointer"
              >
                <Sparkles className="w-3.5 h-3.5" />
                <span>{t("清理建置快取 (builder prune)")}</span>
              </button>
              <button
                type="button"
                disabled={isBusy}
                onClick={() => void handlePrune('system')}
                className="px-3 py-1.5 rounded-lg bg-amber-500/20 border border-amber-500/40 text-amber-200 hover:bg-amber-500/30 disabled:opacity-40 text-xs font-medium flex items-center gap-1.5 cursor-pointer"
              >
                <Trash2 className="w-3.5 h-3.5" />
                <span>{t("一般清理 (system prune)")}</span>
              </button>
              <button
                type="button"
                disabled={isBusy}
                onClick={() => void handlePrune('system_all')}
                className="px-3 py-1.5 rounded-lg bg-rose-500/20 border border-rose-500/40 text-rose-200 hover:bg-rose-500/30 disabled:opacity-40 text-xs font-medium flex items-center gap-1.5 cursor-pointer"
              >
                <Trash2 className="w-3.5 h-3.5" />
                <span>{t("深度清理映像檔 (system prune -a)")}</span>
              </button>
            </div>
          </div>
        </>
      )}
    </div>
  );
}
