import { create } from "zustand";
import { DEFAULT_AI_BRIDGE_STATUS, type AiBridgeStatus } from "@/lib/aiBridge";
import { loadBooleanFromStorage, loadNumberFromStorage, saveToStorage } from "@/lib/storage";

const AUTO_START_KEY = "ai_bridge_auto_start";
export const PORT_KEY = "serial_ai_bridge_port";
export const savedPort = () =>
  loadNumberFromStorage(PORT_KEY, 8765, (value) => Number.isInteger(value) && value >= 1024 && value <= 65535);

/** AI 数据桥接是全局唯一的本机服务，串口、RTT、蓝牙工作台共用这一份状态。 */
interface AiBridgeState {
  autoStart: boolean;
  setAutoStart: (enabled: boolean) => void;
  status: AiBridgeStatus;
  setStatus: (status: AiBridgeStatus) => void;
}

export const useAiBridgeStore = create<AiBridgeState>((set) => ({
  autoStart: loadBooleanFromStorage(AUTO_START_KEY, false),
  setAutoStart: (autoStart) => {
    saveToStorage(AUTO_START_KEY, autoStart);
    set({ autoStart });
  },
  status: DEFAULT_AI_BRIDGE_STATUS,
  setStatus: (status) => set({ status }),
}));
