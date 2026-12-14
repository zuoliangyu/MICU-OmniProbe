import { useState } from "react";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Button } from "@/components/ui/button";
import { Label } from "@/components/ui/label";
import { Input } from "@/components/ui/input";
import { RadioGroup, RadioGroupItem } from "@/components/ui/radio-group";
import { AlertTriangle } from "lucide-react";
import { parseFlashHex } from "@/lib/flashAddress";
import { previewEraseSector } from "@/lib/tauri";
import { formatHex } from "@/lib/utils";

interface EraseDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onConfirm: (mode: "full" | "custom", address?: number, size?: number) => void;
}

export function EraseDialog({ open, onOpenChange, onConfirm }: EraseDialogProps) {
  const [eraseMode, setEraseMode] = useState<"full" | "custom">("full");
  const [address, setAddress] = useState("0x08000000");
  const [size, setSize] = useState("0x10000");

  const [preview, setPreview] = useState<{ address: number; size: number } | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const clearPreview = () => {
    setPreview(null);
    setError("");
  };

  const handleConfirm = async () => {
    if (eraseMode === "full") {
      onConfirm("full");
    } else if (preview) {
      onConfirm("custom", preview.address, preview.size);
    } else {
      const addr = parseFlashHex(address);
      const sz = parseFlashHex(size);
      if (addr === undefined || sz === undefined || sz === 0 || sz > 64 * 1024 * 1024) {
        setError("请输入完整十六进制地址和大小，大小须大于零且不超过 64 MB");
        return;
      }
      setBusy(true);
      setError("");
      try {
        setPreview(await previewEraseSector(addr, sz));
      } catch (error) {
        setError(String(error));
      } finally {
        setBusy(false);
      }
      return;
    }
    clearPreview();
    onOpenChange(false);
  };

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (busy) return;
        clearPreview();
        onOpenChange(next);
      }}
    >
      <DialogContent className="sm:max-w-[425px]">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <AlertTriangle className="h-5 w-5 text-yellow-500" />
            擦除 Flash
          </DialogTitle>
          <DialogDescription>选择擦除模式。此操作不可恢复，请谨慎操作。</DialogDescription>
        </DialogHeader>

        <div className="space-y-4 py-4">
          <RadioGroup
            disabled={busy}
            value={eraseMode}
            onValueChange={(v) => {
              clearPreview();
              setEraseMode(v as "full" | "custom");
            }}
          >
            <div className="flex items-center space-x-2">
              <RadioGroupItem value="full" id="full" />
              <Label htmlFor="full" className="font-normal cursor-pointer">
                全片擦除（推荐）
              </Label>
            </div>
            <div className="text-xs text-muted-foreground ml-6">擦除整个 Flash 存储器，速度快且彻底</div>

            <div className="flex items-center space-x-2 mt-3">
              <RadioGroupItem value="custom" id="custom" />
              <Label htmlFor="custom" className="font-normal cursor-pointer">
                自定义范围擦除
              </Label>
            </div>
            <div className="text-xs text-muted-foreground ml-6">擦除指定地址范围的扇区（高级选项）</div>
          </RadioGroup>

          {eraseMode === "custom" && (
            <div className="glass-section ml-6 mt-3 space-y-3 rounded-2xl p-3">
              <div className="space-y-1">
                <Label htmlFor="address" className="text-xs">
                  起始地址（十六进制）
                </Label>
                <Input
                  id="address"
                  value={address}
                  disabled={busy}
                  onChange={(e) => {
                    clearPreview();
                    setAddress(e.target.value);
                  }}
                  placeholder="0x08000000"
                  className="font-mono text-xs"
                />
              </div>
              <div className="space-y-1">
                <Label htmlFor="size" className="text-xs">
                  擦除大小（十六进制）
                </Label>
                <Input
                  id="size"
                  value={size}
                  disabled={busy}
                  onChange={(e) => {
                    clearPreview();
                    setSize(e.target.value);
                  }}
                  placeholder="0x10000"
                  className="font-mono text-xs"
                />
              </div>
              <div className="text-xs text-muted-foreground">示例：0x08000000 起始，0x10000 大小（64KB）</div>
            </div>
          )}
          {error && (
            <p role="alert" className="text-xs text-destructive">
              {error}
            </p>
          )}
          {preview && (
            <p role="alert" className="text-xs text-destructive">
              实际擦除范围为 {formatHex(preview.address)} 至 {formatHex(preview.address + preview.size - 1)}（含首尾，共{" "}
              {preview.size} 字节）。范围内的完整扇区都将被擦除。
            </p>
          )}
        </div>

        <DialogFooter>
          <Button
            variant="outline"
            disabled={busy}
            onClick={() => {
              clearPreview();
              onOpenChange(false);
            }}
          >
            取消
          </Button>
          <Button variant="destructive" disabled={busy} onClick={handleConfirm}>
            {busy ? "正在检查…" : eraseMode === "custom" && !preview ? "检查擦除范围" : "确认擦除"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
