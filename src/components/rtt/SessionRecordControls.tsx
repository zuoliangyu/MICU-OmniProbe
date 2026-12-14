import { Circle, History } from "lucide-react";
import { create } from "zustand";
import { Button } from "@/components/ui/button";
import { cn } from "@/lib/utils";
import { formatBytes } from "@/lib/formatters";
import { exportSessionFile, importSessionFile } from "@/lib/exporters";
import { finishSessionRecording, replaySession, type SessionStats } from "@/lib/sessionCapture";
import type { SessionSource } from "@/lib/sessionRecord";
import type { ChartConfig } from "@/lib/chartTypes";
import type { RxFramingSettings } from "@/lib/serialTypes";
import type { SerialReceiveResult } from "@/lib/serialReceivePipeline";
import { useLogStore } from "@/stores/logStore";

// 工具栏收起或切换工作台都会卸载按钮，重试所需的快照按来源保存在组件外。
interface PendingSave {
  content: string;
  stats: SessionStats;
  saving: boolean;
}
const usePendingSaves = create<Partial<Record<SessionSource, PendingSave>>>(() => ({}));

interface SessionRecordControlsProps {
  source: SessionSource;
  recording: boolean;
  setRecording: (recording: boolean) => void;
  /** 保存时写入会话头的当前配置 */
  getChartConfig: () => ChartConfig;
  getFraming: () => RxFramingSettings;
  /** 回放前清空现有图表，避免与实时数据混在一起 */
  onBeforeReplay: () => void;
  /** 把回放结果交给对应的 store */
  onReplayed: (result: SerialReceiveResult, chartConfig: ChartConfig) => void;
}

/**
 * 会话录制与回放按钮。三条数据来源共用——录制逻辑本身与来源无关，
 * 差异只在「配置从哪个 store 取」和「结果提交回哪个 store」，故用回调注入。
 */
export function SessionRecordControls({
  source,
  recording,
  setRecording,
  getChartConfig,
  getFraming,
  onBeforeReplay,
  onReplayed,
}: SessionRecordControlsProps) {
  const addLog = useLogStore((state) => state.addLog);
  const pending = usePendingSaves((state) => state[source]);

  const handleToggleRecording = async () => {
    if (pending?.saving) return;
    if (!recording && !pending) {
      setRecording(true);
      addLog("info", "已开始录制会话，停止时可保存为 .ekrec 文件");
      return;
    }

    let snapshot = pending;
    try {
      if (!snapshot) {
        const { stats, content } = finishSessionRecording(source, getChartConfig(), getFraming(), setRecording);
        if (stats.empty) {
          addLog("warn", stats.truncated ? "首个数据块超过容量上限，未保存" : "本次录制没有收到任何数据，未保存");
          return;
        }
        snapshot = { content, stats, saving: false };
      }
      usePendingSaves.setState({ [source]: { ...snapshot, saving: true } });
      const path = await exportSessionFile(snapshot.content, source);
      if (!path) {
        usePendingSaves.setState({ [source]: snapshot });
        addLog("info", "已取消保存，会话暂存在内存中，退出应用前可重试保存");
        return;
      }
      usePendingSaves.setState({ [source]: undefined });
      const { stats } = snapshot;
      addLog("success", `会话已保存到 ${path}（${stats.chunkCount} 块 / ${formatBytes(stats.byteCount)}）`);
      if (stats.truncated) {
        addLog("warn", "录制超出容量上限，文件只包含前一部分数据");
      }
    } catch (error) {
      if (snapshot) usePendingSaves.setState({ [source]: snapshot });
      addLog("error", `保存会话失败: ${error}`);
    }
  };

  const handleReplay = async () => {
    try {
      const file = await importSessionFile();
      if (!file) return;

      const { result, header, chunkCount, channels } = replaySession(file.content);
      if (header.source !== source) {
        addLog("warn", `该文件录制自「${header.source}」，正在当前工作台回放，解析配置可能不适用`);
      }

      if (chunkCount === 0) throw new Error("文件中没有可回放的数据块");
      onBeforeReplay();
      const channelsConfig = result.detectedChannels ?? header.chartConfig.channels;
      onReplayed(result, { ...header.chartConfig, channels: channelsConfig });

      const channelNote = channels.length > 0 ? `，通道 ${channels.join("/")}` : "";
      addLog(
        "success",
        `已回放 ${chunkCount} 个数据块，解析出 ${result.telemetryBatch.points.length} 个数据点${channelNote}` +
          `（录制于 ${header.createdAt}）`
      );
      if (result.telemetryBatch.fail > 0) {
        addLog("warn", `其中 ${result.telemetryBatch.fail} 帧解析失败`);
      }
    } catch (error) {
      addLog("error", `回放会话失败: ${error}`);
    }
  };

  return (
    <>
      <Button
        size="sm"
        variant={recording ? "secondary" : "outline"}
        onClick={handleToggleRecording}
        disabled={pending?.saving}
        className="gap-1"
        title="录制原始字节流，之后可回放并重新解析"
      >
        <Circle className={cn("h-3.5 w-3.5", recording && "fill-red-500 text-red-500")} />
        {pending?.saving ? "保存中…" : pending ? "重试保存" : recording ? "停止并保存" : "录制会话"}
      </Button>
      {pending && !pending.saving && (
        <Button
          size="sm"
          variant="outline"
          onClick={() => {
            if (window.confirm("确定丢弃这次尚未保存的录制吗？此操作无法撤销。")) {
              usePendingSaves.setState({ [source]: undefined });
            }
          }}
        >
          丢弃录制
        </Button>
      )}
      <Button size="sm" variant="outline" onClick={handleReplay} className="gap-1">
        <History className="h-3.5 w-3.5" />
        回放会话
      </Button>
    </>
  );
}
