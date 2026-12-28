use crate::error::{AppError, AppResult};
use crate::probe_log::probe_log;
use crate::state::{AppState, RttState};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use probe_rs::config::MemoryRegion;
use probe_rs::rtt::{Error as RttLibError, Rtt, ScanRegion};
use probe_rs::{Core, MemoryInterface};
use serde::{Deserialize, Serialize};
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, State};

// 地址只是提示，读取前必须重新验证。文件名只用探针、目标、核心的散列。
#[derive(Clone, Default)]
struct AddressCache(Option<std::path::PathBuf>);

impl AddressCache {
    fn new(app: &AppHandle, info: &crate::state::ConnectionInfo, core: usize) -> Self {
        use std::hash::{Hash, Hasher};
        let mut key = std::collections::hash_map::DefaultHasher::new();
        (
            info.probe_serial.as_ref().unwrap_or(&info.probe_name),
            &info.target_name,
            core,
        )
            .hash(&mut key);
        Self(
            app.path()
                .app_cache_dir()
                .ok()
                .map(|dir| dir.join(format!("rtt-{:016x}.addr", key.finish()))),
        )
    }
    fn load(&self) -> Option<u64> {
        std::fs::read_to_string(self.0.as_ref()?).ok()?.parse().ok()
    }
    fn save(&self, address: Option<u64>) {
        if let (Some(path), Some(address)) = (&self.0, address) {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(path, address.to_string());
        }
    }
}

enum Engine {
    Probe(Option<Rtt>),
    #[cfg(windows)]
    Native(crate::jlink::rtt::Stream),
}

/// RTT 通道信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RttChannel {
    pub index: usize,
    pub name: String,
    pub buffer_size: usize,
}

/// RTT 配置响应
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RttConfig {
    pub up_channels: Vec<RttChannel>,
    pub down_channels: Vec<RttChannel>,
    pub control_block_address: Option<u64>,
    /// 实际使用的控制块查找方式说明，例如“ELF 符号 _SEGGER_RTT”
    pub located_by: String,
    /// 使用的探针连接："rtt" 独立 RTT 连接 | "main" 借用烧录连接
    pub session_source: String,
}

/// RTT 启动选项
#[derive(Debug, Clone, Deserialize)]
pub struct RttStartOptions {
    /// 扫描模式: "auto" | "exact" | "range" | "elf"
    pub scan_mode: String,
    /// 精确地址 (scan_mode="exact" 时使用)
    pub address: Option<u64>,
    /// 扫描范围起始地址 (scan_mode="range" 时使用)
    pub range_start: Option<u64>,
    /// 扫描范围大小 (scan_mode="range" 时使用)
    pub range_size: Option<u64>,
    /// ELF 文件路径 (scan_mode="elf" 时使用)，从中读取 `_SEGGER_RTT` 符号地址
    pub elf_path: Option<String>,
    /// 轮询间隔 (毫秒)，默认 10ms
    pub poll_interval: Option<u64>,
    /// 读取时是否暂停目标，默认 false（暂停会影响目标实时性，仅在探针不支持后台访问时使用）
    pub halt_on_read: Option<bool>,
    /// 访问的核心编号，默认 0
    pub core_index: Option<usize>,
    /// 目标失联多久后放弃（毫秒），默认 10 秒；期间持续尝试重新附加
    pub recover_timeout_ms: Option<u64>,
}

/// RTT 数据事件 (发送到前端)。一次轮询的所有通道数据合并为一个事件，字节用 base64 编码，
/// 比 JSON 数字数组小约 3 倍，也减少高吞吐时的事件次数。
#[derive(Debug, Clone, Serialize)]
pub struct RttDataBatch {
    pub timestamp: u64,
    pub chunks: Vec<RttDataChunk>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RttDataChunk {
    pub channel: usize,
    pub data: String,
}

/// RTT 状态事件 (发送到前端)
#[derive(Debug, Clone, Serialize)]
pub struct RttStatusEvent {
    pub running: bool,
    pub error: Option<String>,
    /// 运行中的附加状态："attached" 正常读取 | "recovering" 目标复位或重新烧录后正在重新查找控制块
    pub phase: Option<String>,
    /// 重新附加后的通道信息；仅在控制块变化时携带
    pub config: Option<RttConfig>,
}

/// 控制块查找方式。ELF 模式在启动时解析为精确地址。
#[derive(Debug, Clone)]
struct ScanSpec {
    region: ScanRegion,
    described: String,
    /// ELF 模式记录文件路径：重新烧录后符号地址可能变化，恢复时重新读取
    elf_path: Option<String>,
}

impl ScanSpec {
    fn from_options(options: &RttStartOptions) -> AppResult<Self> {
        match options.scan_mode.as_str() {
            "exact" => {
                let addr = options
                    .address
                    .ok_or_else(|| AppError::InvalidInput("精确地址模式需要填写控制块地址".into()))?;
                Ok(Self {
                    region: ScanRegion::Exact(addr),
                    described: format!("指定地址 0x{addr:08X}"),
                    elf_path: None,
                })
            }
            "range" => {
                let start = options
                    .range_start
                    .ok_or_else(|| AppError::InvalidInput("范围扫描需要填写起始地址".into()))?;
                let size = options.range_size.filter(|s| *s > 0).unwrap_or(0x10000);
                let end = start
                    .checked_add(size)
                    .ok_or_else(|| AppError::InvalidInput("扫描范围超出地址空间".into()))?;
                Ok(Self {
                    region: ScanRegion::range(start..end),
                    described: format!("范围 0x{start:08X}-0x{end:08X}"),
                    elf_path: None,
                })
            }
            "elf" => {
                let path = options
                    .elf_path
                    .as_deref()
                    .filter(|p| !p.trim().is_empty())
                    .ok_or_else(|| AppError::InvalidInput("ELF 模式需要选择固件 ELF 文件".into()))?;
                let addr = find_rtt_symbol(path)?;
                Ok(Self {
                    region: ScanRegion::Exact(addr),
                    described: format!("ELF 符号 _SEGGER_RTT (0x{addr:08X})"),
                    elf_path: Some(path.to_string()),
                })
            }
            _ => Ok(Self {
                region: ScanRegion::Ram,
                described: "自动扫描 RAM".into(),
                elf_path: None,
            }),
        }
    }

    /// 已知地址失效后（例如重新烧录了不同固件）的回退查找方式。
    /// 指定地址/ELF 模式下用户明确给出了位置，回退到整片 RAM 扫描。
    fn fallback(&self) -> Option<ScanRegion> {
        match self.region {
            ScanRegion::Exact(_) => Some(ScanRegion::Ram),
            _ => None,
        }
    }
}

/// 从 ELF 符号表读取 `_SEGGER_RTT` 地址
fn find_rtt_symbol(path: &str) -> AppResult<u64> {
    use object::{Object, ObjectSymbol};
    let bytes = std::fs::read(path).map_err(|e| AppError::InvalidInput(format!("读取 ELF 失败: {e}")))?;
    let obj = object::File::parse(&*bytes).map_err(|e| AppError::InvalidInput(format!("解析 ELF 失败: {e}")))?;
    obj.symbols()
        .find(|s| s.name() == Ok("_SEGGER_RTT"))
        .map(|s| s.address())
        .ok_or_else(|| {
            AppError::RttError(
                "ELF 中没有 _SEGGER_RTT 符号。请确认固件已集成 SEGGER RTT，且选择的是带符号的 ELF/AXF 文件。".into(),
            )
        })
}

/// 内置的 SEGGER RTT 目标端源文件（仓库 RTTBSP/），用户可直接导出到固件工程，无需联网下载
const RTT_SOURCES: &[(&str, &[u8])] = &[
    ("SEGGER_RTT.c", include_bytes!("../../../RTTBSP/SEGGER_RTT.c")),
    ("SEGGER_RTT.h", include_bytes!("../../../RTTBSP/SEGGER_RTT.h")),
    ("SEGGER_RTT_Conf.h", include_bytes!("../../../RTTBSP/SEGGER_RTT_Conf.h")),
    (
        "SEGGER_RTT_printf.c",
        include_bytes!("../../../RTTBSP/SEGGER_RTT_printf.c"),
    ),
];

/// RTT 源文件导出结果。未允许覆盖且目录里已有同名文件时不写入，只返回冲突列表
#[derive(Debug, Clone, Serialize)]
pub struct RttSourcesExport {
    pub written: Vec<String>,
    pub conflicts: Vec<String>,
}

/// 把 SEGGER RTT 源文件写入用户选择的目录
#[tauri::command]
pub fn export_rtt_sources(dir: String, overwrite: bool) -> AppResult<RttSourcesExport> {
    let dir = std::path::Path::new(&dir);
    if !dir.is_absolute() || !dir.is_dir() {
        return Err(AppError::InvalidInput("请选择一个已存在的文件夹".into()));
    }
    let conflicts: Vec<String> = RTT_SOURCES
        .iter()
        .filter(|(name, _)| dir.join(name).exists())
        .map(|(name, _)| name.to_string())
        .collect();
    if !overwrite && !conflicts.is_empty() {
        return Ok(RttSourcesExport {
            written: Vec::new(),
            conflicts,
        });
    }
    for (name, content) in RTT_SOURCES {
        std::fs::write(dir.join(name), content)?;
    }
    Ok(RttSourcesExport {
        written: RTT_SOURCES.iter().map(|(name, _)| name.to_string()).collect(),
        conflicts,
    })
}

const SCAN_TIMEOUT: Duration = Duration::from_secs(30);

// 阻塞调用无法强制中断。超时或取消只使这一代失效，迟到的结果不能启动轮询。
async fn wait_scan<T>(
    mut task: tokio::task::JoinHandle<AppResult<T>>,
    state: &RttState,
    generation: u64,
    timeout: Duration,
) -> AppResult<T> {
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            result = &mut task => {
                if !state.run.is_current(generation) { return Err(AppError::RttError("RTT 启动已取消".into())); }
                return result.map_err(|e| AppError::RttError(format!("RTT 附加任务异常: {e}")))?;
            }
            _ = &mut deadline => {
                state.run.finish(generation);
                return Err(AppError::RttError(format!(
                    "查找 RTT 控制块超时（{} 秒），已取消扫描。底层调用可能仍占用探针，请稍后断开，或改用 ELF / 指定地址。详见 probe.log。",
                    timeout.as_secs()
                )));
            }
            _ = tokio::time::sleep(Duration::from_millis(50)) => {
                if !state.run.is_current(generation) { return Err(AppError::RttError("RTT 启动已取消".into())); }
            }
        }
    }
}

/// 启动 RTT 并开始持续轮询
#[tauri::command]
pub async fn start_rtt(
    options: RttStartOptions,
    state: State<'_, AppState>,
    app_handle: AppHandle,
) -> AppResult<RttConfig> {
    // 检查并占位在同一次原子操作里完成：扫描控制块要几秒，期间重复点击会直接被拒绝
    let generation = state
        .rtt_state
        .run
        .try_start()
        .ok_or_else(|| AppError::RttError("RTT 已在运行或正在启动".to_string()))?;
    let started = Instant::now();

    let prepared = (|| -> AppResult<_> {
        let spec = ScanSpec::from_options(&options)?;
        let poll_interval = options.poll_interval.unwrap_or(10).clamp(1, 1000);
        let halt_on_read = options.halt_on_read.unwrap_or(false);
        let core_index = options.core_index.unwrap_or(0);
        let recover_timeout = Duration::from_millis(options.recover_timeout_ms.unwrap_or(10_000).clamp(1_000, 600_000));
        Ok((spec, poll_interval, halt_on_read, core_index, recover_timeout))
    })();
    let (spec, poll_interval, halt_on_read, core_index, recover_timeout) = match prepared {
        Ok(values) => values,
        Err(e) => {
            state.rtt_state.run.finish(generation);
            return Err(e);
        }
    };

    // 优先用独立 RTT 连接；没有时借用烧录连接，同一探针无需打开两次，烧录时也不用断开
    let (session_slot, source, info) = if let Some(info) = state.rtt_connection_info.lock().clone() {
        (Arc::clone(&state.rtt_session), "rtt", info)
    } else if let Some(info) = state.connection_info.lock().clone() {
        (Arc::clone(&state.session), "main", info)
    } else {
        state.rtt_state.run.finish(generation);
        return Err(AppError::RttError(
            "请先连接设备（烧录连接或 RTT 连接均可）".to_string(),
        ));
    };
    state
        .rtt_state
        .shares_main
        .store(source == "main", std::sync::atomic::Ordering::SeqCst);

    probe_log!(
        "RTT #{generation} 开始查找 来源={source} 探针={} 芯片={} 核心={core_index} 模式={} 上限={}s",
        info.probe_serial.as_deref().unwrap_or(&info.probe_name),
        info.target_name,
        spec.described,
        SCAN_TIMEOUT.as_secs()
    );
    log::info!("开始附加 RTT: {}，核心 {}，连接 {}", spec.described, core_index, source);
    let session_arc = Arc::clone(&session_slot);
    let attach_spec = spec.clone();
    let rescan_epoch = state.rtt_state.rescan_epoch();
    let cache = if matches!(spec.region, ScanRegion::Ram) {
        AddressCache::new(&app_handle, &info, core_index)
    } else {
        AddressCache::default()
    };
    let hints = cache.clone();
    let run = state.rtt_state.clone();
    #[cfg(windows)]
    let native = state.native_rtt.clone();
    #[cfg(windows)]
    let connection = state.rtt_connection_info.clone();
    let task = tokio::task::spawn_blocking(move || {
        let _guard = run.scanning.try_lock().ok_or_else(|| {
            AppError::RttError("上一次扫描尚未退出，探针仍被占用，请稍后重试。详见 probe.log。".into())
        })?;
        let current = || run.run.is_current(generation);
        if !current() {
            return Err(AppError::RttError("RTT 启动已取消".into()));
        }
        let cached = hints.load();
        if let Some(addr) = cached {
            probe_log!("RTT #{generation} 校验缓存 0x{addr:08X}");
        }
        #[cfg(windows)]
        if source == "rtt" {
            let mut guard = native
                .try_lock_for(Duration::from_secs(2))
                .ok_or_else(|| AppError::RttError("J-Link 仍被占用，请稍后重试。详见 probe.log。".into()))?;
            if !current() {
                return Err(AppError::RttError("RTT 启动已取消".into()));
            }
            if let Some(device) = guard.as_mut() {
                if !halt_on_read && core_index == 0 && matches!(attach_spec.region, ScanRegion::Ram) {
                    match device.start(generation, cached, current) {
                        Ok(config) => {
                            return Ok((
                                config,
                                Engine::Native(crate::jlink::rtt::Stream::new(native.clone(), generation)),
                            ))
                        }
                        Err(e) => probe_log!("RTT #{generation} {e}，准备回退到 probe-rs"),
                    }
                }
                if !current() {
                    return Err(AppError::RttError("RTT 启动已取消".into()));
                }
                let options = device.options.clone();
                *guard = None; // 先 Close 并释放 DLL 独占租约，再用 probe-rs 打开。
                *connection.lock() = None;
                let opened = super::probe::open_session(&options)?;
                *session_arc.lock() = Some(opened.session);
                *connection.lock() = Some(opened.connection_info);
            }
        }
        if !current() {
            return Err(AppError::RttError("RTT 启动已取消".into()));
        }
        let (config, rtt) = attach_rtt(&session_arc, core_index, &attach_spec, source, cached, current)?;
        Ok((config, Engine::Probe(Some(rtt))))
    });
    let attached = wait_scan(task, &state.rtt_state, generation, SCAN_TIMEOUT).await;
    let (config, initial_rtt) = match attached {
        Ok(attached) => attached,
        Err(e) => {
            state.rtt_state.run.finish(generation);
            probe_log!("RTT #{generation} 查找结束 {:?} {e}", started.elapsed());
            return Err(e);
        }
    };
    // 启动期间用户点了停止或断开，不再起轮询线程
    if !state
        .rtt_state
        .configure_down(generation, config.down_channels.iter().map(|c| c.index).collect())
    {
        return Err(AppError::RttError("RTT 启动已取消".to_string()));
    }

    cache.save(config.control_block_address);
    probe_log!(
        "RTT #{generation} 附加成功 {:?} {} 地址={:X?}",
        started.elapsed(),
        config.located_by,
        config.control_block_address
    );
    log::info!(
        "RTT 配置: 轮询间隔={}ms, 暂停读取={}, 失联超时={:?}",
        poll_interval,
        halt_on_read,
        recover_timeout
    );
    // 每次轮询都是同步 USB 往返，用独立线程轮询，避免占住 tokio worker
    let poller = Poller {
        cache,
        rtt_state: Arc::clone(&state.rtt_state),
        session: session_slot,
        session_source: source,
        app_handle,
        generation,
        interval: Duration::from_millis(poll_interval),
        halt_on_read,
        core_index,
        recover_timeout,
        spec,
        control_block: config.control_block_address.unwrap_or_default(),
    };
    std::thread::Builder::new()
        .name("rtt-poll".into())
        .spawn(move || poller.run(initial_rtt, rescan_epoch))
        .map_err(|e| {
            state.rtt_state.clear_down(generation);
            state.rtt_state.run.finish(generation);
            AppError::RttError(format!("无法启动 RTT 轮询线程: {}", e))
        })?;

    Ok(config)
}

type SharedSession = Arc<parking_lot::Mutex<Option<probe_rs::Session>>>;

fn channel_info(rtt: &mut Rtt, located_by: String, session_source: &str) -> RttConfig {
    RttConfig {
        up_channels: rtt
            .up_channels()
            .iter()
            .map(|c| RttChannel {
                index: c.number(),
                name: c.name().unwrap_or("").to_string(),
                buffer_size: c.buffer_size(),
            })
            .collect(),
        down_channels: rtt
            .down_channels()
            .iter()
            .map(|c| RttChannel {
                index: c.number(),
                name: c.name().unwrap_or("").to_string(),
                buffer_size: c.buffer_size(),
            })
            .collect(),
        control_block_address: Some(rtt.ptr()),
        located_by,
        session_source: session_source.to_string(),
    }
}

/// 把 probe-rs 的 RTT 错误翻译成可操作的提示。按错误类型区分，而不是匹配错误文本。
fn describe_attach_error(e: &RttLibError, spec: &ScanSpec) -> String {
    match e {
        RttLibError::ControlBlockNotFound | RttLibError::NoControlBlockLocation => format!(
            "未找到 RTT 控制块（{}）。请确认：1) 固件已集成 SEGGER RTT 并已执行到 SEGGER_RTT_Init 之后；\
             2) 目标正在运行而不是停在复位或断点处；3) RAM 较大时改用 ELF 符号或指定地址。",
            spec.described
        ),
        RttLibError::MultipleControlBlocksFound(addrs) => format!(
            "在扫描范围内找到多个 RTT 控制块（{}）。请改用指定地址或 ELF 符号模式。",
            addrs
                .iter()
                .map(|a| format!("0x{a:08X}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        RttLibError::ControlBlockCorrupted(detail) => {
            format!("RTT 控制块内容异常：{detail}。目标可能尚未完成初始化，或地址指向的不是控制块。")
        }
        RttLibError::Probe(inner) => format!("访问目标内存失败：{inner}。请检查接线、目标供电和时钟速度。"),
        other => format!("无法附加 RTT：{other}"),
    }
}

/// 轮询线程直接接管已附加的控制块，避免首轮重复附加时清空刚入队的命令。
fn attach_rtt(
    session: &SharedSession,
    core_index: usize,
    spec: &ScanSpec,
    source: &str,
    cached: Option<u64>,
    current: impl Fn() -> bool,
) -> AppResult<(RttConfig, Rtt)> {
    probe_log!("RTT probe-rs 等待 {source} 会话");
    let mut guard = session
        .try_lock_for(Duration::from_secs(2))
        .ok_or_else(|| AppError::RttError("探针仍被占用，请等待当前操作结束后重试。".into()))?;
    if !current() {
        return Err(AppError::RttError("RTT 启动已取消".into()));
    }
    let session = guard
        .as_mut()
        .ok_or(AppError::RttError("设备连接已断开，请重新连接".to_string()))?;
    let core_count = session.target().cores.len();
    if core_index >= core_count {
        return Err(AppError::InvalidInput(format!(
            "核心编号 {core_index} 超出范围，目标只有 {core_count} 个核心"
        )));
    }
    let mut core = session
        .core(core_index)
        .map_err(|e| AppError::RttError(e.to_string()))?;

    let attach_start = Instant::now();
    if let Some(addr) = cached {
        let in_ram = core
            .memory_regions()
            .filter_map(MemoryRegion::as_ram_region)
            .any(|r| !r.is_alias && r.range.contains(&addr) && r.range.end - addr >= 24);
        if in_ram && addr % 4 == 0 {
            if let Ok(mut rtt) = Rtt::attach_at(&mut core, addr) {
                return Ok((channel_info(&mut rtt, "缓存地址".into(), source), rtt));
            }
        }
    }
    if !current() {
        return Err(AppError::RttError("RTT 启动已取消".into()));
    }
    let mut rtt = locate_with_cancel(&mut core, &spec.region, None, current).map_err(|e| {
        log::error!("RTT 附加失败 (耗时 {:?}): {}", attach_start.elapsed(), e);
        AppError::RttError(describe_attach_error(&e, spec))
    })?;
    log::info!(
        "RTT 附加成功，耗时: {:?}，控制块地址: 0x{:08X}",
        attach_start.elapsed(),
        rtt.ptr()
    );
    Ok((channel_info(&mut rtt, spec.described.clone(), source), rtt))
}

enum PollError {
    /// session 被其他操作占用，本轮跳过
    Busy,
    /// 可重试的错误；持续超过失联超时后结束轮询
    Transient(String),
    /// 无法继续，结束轮询
    Fatal(String),
}

/// 一轮轮询的结果
#[derive(Default)]
struct PollOutcome {
    chunks: Vec<RttDataChunk>,
    /// 本轮重新附加到了控制块（地址或通道可能已变化）
    reattached: Option<RttConfig>,
}

struct Poller {
    cache: AddressCache,
    rtt_state: Arc<RttState>,
    session: SharedSession,
    session_source: &'static str,
    app_handle: AppHandle,
    generation: u64,
    interval: Duration,
    halt_on_read: bool,
    core_index: usize,
    recover_timeout: Duration,
    spec: ScanSpec,
    /// 上一次成功附加的控制块地址，重新附加时优先尝试
    control_block: u64,
}

impl Poller {
    fn emit_status(&self, running: bool, error: Option<String>, phase: Option<&str>, config: Option<RttConfig>) {
        let _ = self.app_handle.emit(
            "rtt-status",
            RttStatusEvent {
                running,
                error,
                phase: phase.map(str::to_string),
                config,
            },
        );
    }

    fn run(mut self, mut engine: Engine, mut rescan_epoch: u64) {
        if !self.rtt_state.run.is_current(self.generation) {
            self.rtt_state.clear_down(self.generation);
            return;
        }
        log::info!(
            "RTT 轮询启动: 间隔={:?}, 暂停读取={}, 控制块地址=0x{:08X}",
            self.interval,
            self.halt_on_read,
            self.control_block
        );
        self.emit_status(true, None, Some("attached"), None);

        let mut next_tick = Instant::now();
        let mut buffer = vec![0u8; 16 * 1024];
        // 控制块位置在一次运行内通常不变：缓存 Rtt 对象，只在读失败或烧录后重新附加
        // 第一次失败的时间；按时长而不是次数判断失联，目标复位、长时间启动都能等到
        let mut failing_since: Option<Instant> = None;
        let mut last_warn = Instant::now();
        // 最近一次收到数据（或附加）的时间，以及下一次允许做切换检查的时间
        let mut last_activity = Instant::now();
        let mut next_switch_check = Instant::now();

        let error = loop {
            // 错过的周期直接跳过，不补发
            next_tick += self.interval;
            let now = Instant::now();
            if next_tick > now {
                std::thread::sleep(next_tick - now);
            } else {
                next_tick = now;
            }

            if !self.rtt_state.run.is_current(self.generation) {
                log::info!("RTT 轮询任务停止");
                break None;
            }

            // 烧录/擦除期间不碰探针；结束后若固件可能变化，丢弃控制块重新查找
            if self.rtt_state.is_suspended() {
                continue;
            }
            let epoch = self.rtt_state.rescan_epoch();
            if epoch != rescan_epoch {
                rescan_epoch = epoch;
                let rescan = match &mut engine {
                    Engine::Probe(rtt) => rtt.take().is_some(),
                    #[cfg(windows)]
                    Engine::Native(_) => false,
                };
                if rescan {
                    log::info!("目标固件可能已更新，重新查找 RTT 控制块");
                    self.emit_status(true, None, Some("recovering"), None);
                }
            }

            // 暂停读取模式下目标不支持后台访问，不在运行中扫描内存
            let check_switch = !self.halt_on_read
                && last_activity.elapsed() >= SWITCH_CHECK_IDLE
                && Instant::now() >= next_switch_check;
            let poll_started = Instant::now();
            let polled = match &mut engine {
                Engine::Probe(rtt) => self.poll_once(rtt, &mut buffer, check_switch),
                #[cfg(windows)]
                Engine::Native(stream) => self.poll_native(stream, &mut buffer, check_switch),
            };
            if !self.rtt_state.run.is_current(self.generation) {
                break None;
            }
            if check_switch {
                // 整片扫描的耗时随 RAM 大小和探针速度变化，按耗时拉开间隔，避免把探针占满
                let delay = match &engine {
                    Engine::Probe(_) => SWITCH_CHECK_IDLE.max(poll_started.elapsed() * 10),
                    #[cfg(windows)]
                    Engine::Native(_) => Duration::from_millis(40).max(poll_started.elapsed()),
                };
                next_switch_check = Instant::now() + delay;
            }
            match polled {
                Ok(outcome) => {
                    if let Some(config) = &outcome.reattached {
                        self.cache.save(config.control_block_address);
                    }
                    if !outcome.chunks.is_empty() || outcome.reattached.is_some() {
                        last_activity = Instant::now();
                    }
                    if failing_since.take().is_some() || outcome.reattached.is_some() {
                        self.emit_status(true, None, Some("attached"), outcome.reattached);
                    }
                    if !outcome.chunks.is_empty() {
                        let batch = RttDataBatch {
                            timestamp: unix_millis(),
                            chunks: outcome.chunks,
                        };
                        if let Err(e) = self.app_handle.emit("rtt-data", &batch) {
                            log::error!("发送 RTT 数据事件失败: {}", e);
                        }
                    }
                }
                Err(PollError::Busy) => {}
                Err(PollError::Fatal(msg)) => break Some(msg),
                Err(PollError::Transient(msg)) => {
                    let since = *failing_since.get_or_insert_with(|| {
                        probe_log!("RTT #{} 开始恢复 {msg}", self.generation);
                        self.emit_status(true, None, Some("recovering"), None);
                        Instant::now()
                    });
                    if since.elapsed() >= self.recover_timeout {
                        log::error!("RTT 持续 {:?} 无法恢复: {}", self.recover_timeout, msg);
                        break Some(format!(
                            "目标失联超过 {} 秒，RTT 已停止：{}",
                            self.recover_timeout.as_secs(),
                            msg
                        ));
                    }
                    if last_warn.elapsed() >= Duration::from_secs(2) {
                        last_warn = Instant::now();
                        log::warn!("RTT 正在恢复: {}", msg);
                    }
                    // 失联期间放慢重试，避免整片扫描把探针占满
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        };

        self.rtt_state.clear_down(self.generation);
        probe_log!("RTT #{} 轮询退出 错误={error:?}", self.generation);
        // 结束事件只发一次，错误原因不会被随后的空状态覆盖；
        // 已被新一轮启动取代时不发，避免把新一轮误报为已停止。
        if self.rtt_state.run.finish(self.generation) || !self.rtt_state.is_running() {
            self.emit_status(false, error, None, None);
        }
        log::info!("RTT 轮询任务已完全结束");
    }

    #[cfg(windows)]
    fn poll_native(
        &mut self,
        stream: &crate::jlink::rtt::Stream,
        buffer: &mut [u8],
        check_switch: bool,
    ) -> Result<PollOutcome, PollError> {
        let mut guard = stream.slot.lock();
        let current = || self.rtt_state.run.is_current(self.generation);
        if !current() {
            return Err(PollError::Busy);
        }
        let device = guard.as_mut().ok_or_else(|| PollError::Fatal("J-Link 已断开".into()))?;
        let mut outcome = PollOutcome::default();
        if let Some(config) = &device.config {
            for channel in &config.up_channels {
                match device.read(channel.index, buffer) {
                    Ok(0) => {}
                    Ok(count) => outcome.chunks.push(RttDataChunk {
                        channel: channel.index,
                        data: BASE64.encode(&buffer[..count]),
                    }),
                    Err(error) => {
                        device.stop();
                        return Err(PollError::Transient(error));
                    }
                }
            }
        }
        let mut hint = None;
        if device.config.is_some() {
            if self.control_block == 0 && !check_switch && device.discovering() {
                if let Some(candidate) = device.next_candidate(false) {
                    self.control_block = candidate;
                    self.cache.save(Some(candidate));
                }
            }
            if check_switch && outcome.chunks.is_empty() {
                let address = device
                    .config
                    .as_ref()
                    .and_then(|cfg| cfg.control_block_address)
                    .or((self.control_block != 0).then_some(self.control_block));
                hint = device.next_candidate(true);
                if hint.is_some() || address.is_some_and(|addr| !device.valid(addr)) {
                    device.stop();
                }
            }
        }
        if device.config.is_none() {
            let config = device
                .start(self.generation, hint, current)
                .map_err(PollError::Transient)?;
            self.control_block = config.control_block_address.unwrap_or_default();
            self.rtt_state
                .configure_down(self.generation, config.down_channels.iter().map(|c| c.index).collect());
            outcome.reattached = Some(config);
        }
        flush_down(&self.rtt_state, self.generation, |index, data| {
            device.write(index, data)
        })
        .map_err(PollError::Transient)?;
        Ok(outcome)
    }

    /// 执行一次 RTT 轮询：必要时重新附加，读取所有上行通道，再写出排队的下行数据。
    /// check_switch 为真且本轮没有数据时，顺带检查固件是否换了控制块。
    fn poll_once(
        &mut self,
        rtt: &mut Option<Rtt>,
        buffer: &mut [u8],
        check_switch: bool,
    ) -> Result<PollOutcome, PollError> {
        let Some(mut session_guard) = self.session.try_lock_for(Duration::from_millis(500)) else {
            log::debug!("无法获取 RTT session 锁（可能被其他操作占用）");
            return Err(PollError::Busy);
        };
        if !self.rtt_state.run.is_current(self.generation) {
            return Err(PollError::Busy);
        }
        let Some(session) = session_guard.as_mut() else {
            return Err(PollError::Fatal("设备连接已断开".to_string()));
        };
        let mut core = session
            .core(self.core_index)
            .map_err(|e| PollError::Transient(format!("无法访问目标芯片: {}", e)))?;

        let mut outcome = PollOutcome::default();
        if rtt.is_none() {
            let mut attached = self.reattach(&mut core)?;
            let located_by = if attached.ptr() == self.control_block {
                self.spec.described.clone()
            } else {
                format!("重新扫描 (0x{:08X})", attached.ptr())
            };
            self.control_block = attached.ptr();
            outcome.reattached = Some(channel_info(&mut attached, located_by, self.session_source));
            if !self.rtt_state.configure_down(
                self.generation,
                attached.down_channels().iter().map(|c| c.number()).collect(),
            ) {
                return Err(PollError::Busy);
            }
            *rtt = Some(attached);
        }
        let attached = rtt.as_mut().expect("上面已确保附加");

        // 根据设置决定是否暂停目标
        let was_running = if self.halt_on_read {
            match core.core_halted() {
                Ok(false) => {
                    core.halt(Duration::from_millis(50))
                        .map_err(|e| PollError::Transient(format!("暂停目标芯片失败: {e}")))?;
                    true
                }
                Ok(true) => false,
                Err(e) => return Err(PollError::Transient(format!("检查核心状态失败: {e}"))),
            }
        } else {
            false
        };

        let result = transfer(&mut core, attached, buffer, &self.rtt_state, self.generation);

        if was_running {
            if let Err(e) = core.run() {
                log::warn!("恢复目标芯片运行失败: {}", e);
                let _ = core.run();
            }
        }

        match result {
            Ok(chunks) => {
                if chunks.is_empty() && check_switch && outcome.reattached.is_none() {
                    match self.check_switch(&mut core, attached) {
                        SwitchCheck::Keep => {}
                        SwitchCheck::Lost => {
                            log::info!("RTT 控制块 0x{:08X} 已被覆盖，重新查找", self.control_block);
                            *rtt = None;
                        }
                        SwitchCheck::To(mut next) => {
                            log::info!(
                                "RTT 控制块 0x{:08X} 已停用，切换到有数据的 0x{:08X}",
                                self.control_block,
                                next.ptr()
                            );
                            self.control_block = next.ptr();
                            let located_by = format!("控制块切换 (0x{:08X})", next.ptr());
                            outcome.reattached = Some(channel_info(&mut next, located_by, self.session_source));
                            self.rtt_state.configure_down(
                                self.generation,
                                next.down_channels().iter().map(|c| c.number()).collect(),
                            );
                            *rtt = Some(next);
                        }
                    }
                }
                outcome.chunks = chunks;
                Ok(outcome)
            }
            // 已读到的数据仍然上报；Rtt 丢弃后下一轮重新附加
            Err((chunks, msg)) => {
                *rtt = None;
                if chunks.is_empty() && outcome.reattached.is_none() {
                    Err(PollError::Transient(msg))
                } else {
                    outcome.chunks = chunks;
                    Ok(outcome)
                }
            }
        }
    }

    /// 先试上次的地址；失败后按原查找方式（或其回退方式）重新扫描，覆盖重新烧录后控制块移位的情况
    fn reattach(&self, core: &mut probe_rs::Core) -> Result<Rtt, PollError> {
        // ELF 模式：文件可能已被重新编译，先按最新符号地址查找
        if let Some(addr) = self.spec.elf_path.as_deref().and_then(|p| find_rtt_symbol(p).ok()) {
            if let Ok(rtt) = Rtt::attach_at(core, addr) {
                return Ok(rtt);
            }
        }
        if self.control_block != 0 {
            if let Ok(rtt) = Rtt::attach_at(core, self.control_block) {
                return Ok(rtt);
            }
        }
        let region = match &self.spec.region {
            ScanRegion::Exact(addr) if *addr == self.control_block => self.spec.fallback(),
            region => Some(region.clone()),
        };
        let Some(region) = region else {
            return Err(PollError::Transient(format!(
                "控制块 0x{:08X} 暂不可用",
                self.control_block
            )));
        };
        locate_with_cancel(core, &region, Some(self.control_block), || {
            self.rtt_state.run.is_current(self.generation)
        })
        .map_err(|e| PollError::Transient(describe_attach_error(&e, &self.spec)))
    }

    /// 长时间没有数据时检查控制块是否已换人。Bootloader 跳转 App（或复位回 Bootloader）后，
    /// 旧控制块常常原样留在 RAM 里：读起来不报错，只是再也不会有新数据。
    fn check_switch(&self, core: &mut Core, current: &Rtt) -> SwitchCheck {
        let mut id = [0u8; Rtt::RTT_ID.len()];
        if core.read(current.ptr(), &mut id).is_err() {
            // 读不到交给下一轮正常读取去判断失联
            return SwitchCheck::Keep;
        }
        if id != Rtt::RTT_ID {
            return SwitchCheck::Lost;
        }
        // 指定地址 / ELF 模式由用户给定了位置，只在原控制块失效时才去别处找
        if matches!(self.spec.region, ScanRegion::Exact(_)) {
            return SwitchCheck::Keep;
        }
        let mut result = SwitchCheck::Keep;
        let _ = scan_blocks(
            core,
            &self.spec.region,
            false,
            || self.rtt_state.run.is_current(self.generation),
            |core, addr| {
                if addr == current.ptr() {
                    return false;
                }
                if let Ok(mut rtt) = Rtt::attach_at(core, addr) {
                    if has_pending_data(core, &mut rtt) {
                        result = SwitchCheck::To(rtt);
                        return true;
                    }
                }
                false
            },
        );
        result
    }
}

/// 空闲检查的结论
enum SwitchCheck {
    Keep,
    /// 当前控制块已被覆盖，下一轮重新查找
    Lost,
    /// 另一个控制块里有待读数据，固件已换用它
    To(Rtt),
}

/// 连续多久没有数据才检查控制块是否切换
const SWITCH_CHECK_IDLE: Duration = Duration::from_secs(1);

/// 在内存里找出全部控制块的偏移。probe-rs 的扫描每段内存只取第一个，
/// Bootloader 和 App 各有一个控制块时会一直附加到地址较低、可能早已停用的那个。
pub(crate) fn control_block_offsets(mem: &[u8]) -> impl Iterator<Item = usize> + '_ {
    mem.windows(Rtt::RTT_ID.len())
        .enumerate()
        .filter(|(_, window)| *window == Rtt::RTT_ID)
        .map(|(offset, _)| offset)
}

/// 分段读取，命中有数据的控制块就停止。多读 16 字节覆盖跨块标识。
fn scan_blocks(
    core: &mut Core,
    region: &ScanRegion,
    trace: bool,
    current: impl Fn() -> bool,
    mut visit: impl FnMut(&mut Core, u64) -> bool,
) -> Result<(), RttLibError> {
    let ranges: Vec<Range<u64>> = match region {
        ScanRegion::Exact(addr) => {
            visit(core, *addr);
            return Ok(());
        }
        ScanRegion::Ram => core
            .memory_regions()
            .filter_map(MemoryRegion::as_ram_region)
            .filter(|r| !r.is_alias)
            .map(|r| r.range.clone())
            .collect(),
        ScanRegion::Ranges(ranges) => ranges.clone(),
    };
    if ranges.is_empty() {
        return Err(RttLibError::NoControlBlockLocation);
    }
    let mut found = false;
    let mut read_error = None;
    const STEP: usize = 16 * 1024;
    let mut mem = vec![0u8; STEP + Rtt::RTT_ID.len()];
    for range in ranges {
        for base in (range.start..range.end).step_by(STEP) {
            if !current() {
                return Err(RttLibError::ControlBlockNotFound);
            }
            let len = (range.end - base).min(mem.len() as u64) as usize;
            if trace {
                probe_log!("probe-rs 读取 RAM 0x{base:08X} 长度={len}");
            }
            let started = Instant::now();
            if let Err(e) = core.read(base, &mut mem[..len]) {
                if trace {
                    probe_log!("RAM 读取失败 0x{base:08X} {:?} {e}", started.elapsed());
                }
                read_error = Some(e);
                break;
            }
            if trace {
                probe_log!("RAM 读取完成 0x{base:08X} {:?}", started.elapsed());
            }
            if !current() {
                return Err(RttLibError::ControlBlockNotFound);
            }
            for offset in control_block_offsets(&mem[..len]).take_while(|offset| *offset < STEP) {
                found = true;
                if visit(core, base + offset as u64) {
                    return Ok(());
                }
            }
        }
    }
    match (!found, read_error) {
        (true, Some(e)) => Err(RttLibError::Probe(e)),
        (true, None) => Err(RttLibError::ControlBlockNotFound),
        _ => Ok(()),
    }
}

/// 有上行通道存着未读数据，说明固件正在往这个控制块里写
fn has_pending_data(core: &mut Core, rtt: &mut Rtt) -> bool {
    let mut probe = [0u8; 1];
    rtt.up_channels()
        .iter_mut()
        .any(|ch| ch.peek(core, &mut probe).is_ok_and(|n| n > 0))
}

/// 查找并附加控制块。多个控制块并存时选固件正在使用的那个：
/// 优先有待读数据的，其次是 prefer（上次附加的地址），最后取第一个。
fn locate_with_cancel(
    core: &mut Core,
    region: &ScanRegion,
    prefer: Option<u64>,
    current: impl Fn() -> bool,
) -> Result<Rtt, RttLibError> {
    if let ScanRegion::Exact(addr) = region {
        return Rtt::attach_at(core, *addr);
    }
    let mut fallback: Option<Rtt> = None;
    let mut last_error = None;
    scan_blocks(core, region, prefer.is_none(), current, |core, addr| {
        if prefer.is_none() {
            probe_log!("校验 RTT 控制块 0x{addr:08X}");
        }
        match Rtt::attach_at(core, addr) {
            Ok(mut rtt) => {
                if has_pending_data(core, &mut rtt) {
                    fallback = Some(rtt);
                    return true;
                }
                if fallback.is_none() || prefer == Some(addr) {
                    fallback = Some(rtt);
                }
            }
            Err(e) => last_error = Some(e),
        }
        false
    })?;
    fallback.ok_or(last_error.unwrap_or(RttLibError::ControlBlockNotFound))
}

/// 读取所有上行通道，再写出下行队列。出错时返回已读到的数据和错误信息。
fn transfer(
    core: &mut probe_rs::Core,
    rtt: &mut Rtt,
    buffer: &mut [u8],
    rtt_state: &RttState,
    generation: u64,
) -> Result<Vec<RttDataChunk>, (Vec<RttDataChunk>, String)> {
    let mut chunks = Vec::new();
    for ch in rtt.up_channels().iter_mut() {
        let channel = ch.number();
        // 单轮最多读一个缓冲区；读满说明还有余量，继续读到空为止，避免高吞吐时目标端溢出
        loop {
            match ch.read(core, buffer) {
                Ok(0) => break,
                Ok(count) => {
                    chunks.push(RttDataChunk {
                        channel,
                        data: BASE64.encode(&buffer[..count]),
                    });
                    if count < buffer.len() {
                        break;
                    }
                }
                Err(e) => return Err((chunks, format!("读取 RTT 通道 {channel} 失败: {e}"))),
            }
        }
    }

    match flush_down(rtt_state, generation, |channel, data| {
        let Some(ch) = rtt.down_channels().iter_mut().find(|c| c.number() == channel) else {
            log::warn!("下行通道 {} 不存在，丢弃 {} 字节", channel, data.len());
            return Ok(data.len());
        };
        ch.write(core, data).map_err(|e| e.to_string())
    }) {
        Ok(()) => Ok(chunks),
        Err(e) => Err((chunks, e)),
    }
}

fn flush_down(
    rtt_state: &RttState,
    generation: u64,
    mut write: impl FnMut(usize, &[u8]) -> Result<usize, String>,
) -> Result<(), String> {
    // 下行：一次只处理队首；目标缓冲区放不下时留下剩余部分，下一轮继续
    let mut down = rtt_state.down.lock();
    if down.generation != generation || !rtt_state.run.is_current(generation) {
        return Ok(());
    }
    while let Some((channel, data)) = down.pending.front_mut() {
        match write(*channel, data) {
            Ok(written) if written >= data.len() => {
                down.pending.pop_front();
            }
            Ok(written) => {
                data.drain(..written);
                break;
            }
            Err(e) => return Err(format!("写入 RTT 下行通道 {channel} 失败: {e}")),
        }
    }
    Ok(())
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// 下行队列上限，防止目标不读取时无限堆积
const MAX_DOWN_PENDING: usize = 64 * 1024;

#[derive(Debug, Deserialize)]
pub struct RttWriteOptions {
    pub channel: usize,
    /// 原始字节；与 text 二选一
    pub data: Option<Vec<u8>>,
    pub text: Option<String>,
    #[serde(default = "default_encoding")]
    pub encoding: String,
    #[serde(default)]
    pub line_ending: String,
}

fn default_encoding() -> String {
    "utf-8".into()
}

/// 向下行通道发送数据。数据进入队列，由轮询线程在下一轮写入目标；返回入队字节数。
#[tauri::command]
pub async fn write_rtt(options: RttWriteOptions, state: State<'_, AppState>) -> AppResult<usize> {
    let bytes = match (options.data, options.text) {
        (Some(data), _) => data,
        (None, Some(text)) => super::serial::encode_serial_text(text, &options.encoding, &options.line_ending),
        (None, None) => return Err(AppError::InvalidInput("没有要发送的数据".into())),
    };
    queue_down(&state.rtt_state, options.channel, bytes)
}

/// 把数据放入下行队列；界面发送与 AI 桥接共用这一处校验。
pub(crate) fn queue_down(rtt: &RttState, channel: usize, bytes: Vec<u8>) -> AppResult<usize> {
    if !rtt.is_running() {
        return Err(AppError::RttError("RTT 未运行，请先启动".into()));
    }
    if bytes.is_empty() {
        return Ok(0);
    }
    let mut down = rtt.down.lock();
    if !rtt.run.is_current(down.generation) {
        return Err(AppError::RttError("RTT 正在启动或已停止，暂不能发送".into()));
    }
    if !down.channels.contains(&channel) {
        return Err(AppError::RttError(if down.channels.is_empty() {
            "目标固件没有可用的下行通道（SEGGER_RTT_MAX_NUM_DOWN_BUFFERS 为 0，或 RTT 正在重新附加）".into()
        } else {
            format!("下行通道 {} 不存在", channel)
        }));
    }
    if down.pending_bytes() + bytes.len() > MAX_DOWN_PENDING {
        return Err(AppError::RttError(
            "下行发送队列已满：目标没有及时读取下行缓冲区（固件需要调用 SEGGER_RTT_Read / SEGGER_RTT_GetKey）".into(),
        ));
    }
    let len = bytes.len();
    down.pending.push_back((channel, bytes));
    Ok(len)
}

/// 停止 RTT
#[tauri::command]
pub async fn stop_rtt(state: State<'_, AppState>) -> AppResult<()> {
    // 启动中（扫描控制块期间）也会被取消：启动流程扫描结束后检查代次，不再起轮询线程
    if state.rtt_state.is_running() {
        state.rtt_state.run.stop();
        probe_log!("RTT 收到取消或停止请求 扫描中={}", state.rtt_state.scanning.is_locked());
        log::info!("RTT 停止请求已发送");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(mode: &str) -> RttStartOptions {
        RttStartOptions {
            scan_mode: mode.into(),
            address: None,
            range_start: None,
            range_size: None,
            elf_path: None,
            poll_interval: None,
            halt_on_read: None,
            core_index: None,
            recover_timeout_ms: None,
        }
    }

    #[test]
    fn scan_timeout_and_cancellation_cannot_retire_a_new_run() {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                let state = RttState::default();
                let first = state.run.try_start().unwrap();
                let task = tokio::spawn(std::future::pending::<AppResult<()>>());
                let error = wait_scan(task, &state, first, Duration::from_millis(10))
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains("超时"));
                assert!(!state.run.is_running());
                let second = state.run.try_start().unwrap();
                state.run.stop();
                let third = state.run.try_start().unwrap();
                let late = tokio::spawn(async { Ok(()) });
                let error = wait_scan(late, &state, second, SCAN_TIMEOUT).await.unwrap_err();
                assert!(error.to_string().contains("取消"));
                assert!(state.run.is_current(third));
            });
    }

    #[test]
    fn address_cache_reuses_valid_numbers_and_ignores_damage() {
        let path = std::env::temp_dir().join(format!("micu-rtt-{}.addr", uuid::Uuid::new_v4()));
        let cache = AddressCache(Some(path.clone()));
        assert_eq!(cache.load(), None);
        cache.save(Some(0x2400_0040));
        assert_eq!(cache.load(), Some(0x2400_0040));
        std::fs::write(&path, "invalid").unwrap();
        assert_eq!(cache.load(), None);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn partial_down_write_preserves_remainder() {
        let state = RttState::default();
        let run = state.run.start();
        assert!(state.configure_down(run, vec![1]));
        queue_down(&state, 1, vec![1, 2, 3]).unwrap();
        flush_down(&state, run, |_, _| Ok(2)).unwrap();
        flush_down(&state, run, |channel, bytes| {
            assert_eq!(channel, 1);
            assert_eq!(bytes, &[3]);
            Ok(1)
        })
        .unwrap();
        assert_eq!(state.down.lock().pending_bytes(), 0);
    }

    #[test]
    fn down_queue_is_isolated_across_rapid_restarts() {
        let state = RttState::default();
        let first = state.run.start();
        assert!(state.configure_down(first, vec![0]));
        assert_eq!(queue_down(&state, 0, vec![1]).unwrap(), 1);
        state.run.stop();
        let second = state.run.start();
        assert!(queue_down(&state, 0, vec![2]).is_err());
        assert!(state.configure_down(second, vec![1]));
        assert_eq!(queue_down(&state, 1, vec![3]).unwrap(), 1);
        assert!(!state.configure_down(first, vec![0]));
        state.clear_down(first);
        let down = state.down.lock();
        assert_eq!(down.channels, vec![1]);
        assert_eq!(down.pending.len(), 1);
        assert_eq!(down.pending[0], (1, vec![3]));
    }

    #[test]
    fn exact_mode_requires_address_and_falls_back_to_ram() {
        assert!(ScanSpec::from_options(&options("exact")).is_err());
        let spec = ScanSpec::from_options(&RttStartOptions {
            address: Some(0x2000_0400),
            ..options("exact")
        })
        .unwrap();
        assert!(matches!(spec.region, ScanRegion::Exact(0x2000_0400)));
        assert!(matches!(spec.fallback(), Some(ScanRegion::Ram)));
    }

    #[test]
    fn range_mode_rejects_overflow_and_has_no_fallback() {
        let overflow = RttStartOptions {
            range_start: Some(u64::MAX - 1),
            range_size: Some(0x100),
            ..options("range")
        };
        assert!(ScanSpec::from_options(&overflow).is_err());
        let spec = ScanSpec::from_options(&RttStartOptions {
            range_start: Some(0x2000_0000),
            range_size: Some(0x1000),
            ..options("range")
        })
        .unwrap();
        assert!(spec.fallback().is_none());
    }

    #[test]
    fn unknown_mode_scans_ram() {
        let spec = ScanSpec::from_options(&options("auto")).unwrap();
        assert!(matches!(spec.region, ScanRegion::Ram));
    }

    #[test]
    fn elf_mode_reports_missing_file() {
        let spec = ScanSpec::from_options(&RttStartOptions {
            elf_path: Some("Z:/micu-nonexistent/fw.elf".into()),
            ..options("elf")
        });
        assert!(spec.is_err());
        assert!(ScanSpec::from_options(&options("elf")).is_err());
    }

    #[test]
    fn attach_errors_are_classified_by_variant() {
        let spec = ScanSpec::from_options(&options("auto")).unwrap();
        let not_found = describe_attach_error(&RttLibError::ControlBlockNotFound, &spec);
        assert!(not_found.contains("未找到 RTT 控制块"));
        let multiple = describe_attach_error(
            &RttLibError::MultipleControlBlocksFound(vec![0x2000_0000, 0x2000_1000]),
            &spec,
        );
        assert!(multiple.contains("0x20000000") && multiple.contains("多个"));
        let corrupted = describe_attach_error(&RttLibError::ControlBlockCorrupted("bad".into()), &spec);
        assert!(!corrupted.contains("未找到"), "控制块损坏不应被报成未找到");
    }

    #[test]
    fn finds_every_control_block_in_one_region() {
        // Bootloader 和 App 的控制块在同一段 RAM 里：两个都要找到，不能只取第一个
        let mut mem = vec![0u8; 256];
        mem[0x10..0x20].copy_from_slice(&Rtt::RTT_ID);
        mem[0xA4..0xB4].copy_from_slice(&Rtt::RTT_ID);
        assert_eq!(control_block_offsets(&mem).collect::<Vec<_>>(), vec![0x10, 0xA4]);
        assert_eq!(control_block_offsets(&[0u8; 64]).count(), 0);
        assert_eq!(control_block_offsets(&Rtt::RTT_ID[..8]).count(), 0);
    }

    #[test]
    fn export_sources_reports_conflicts_before_overwriting() {
        let dir = std::env::temp_dir().join(format!("micu-rtt-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir_str = dir.to_string_lossy().into_owned();

        let first = export_rtt_sources(dir_str.clone(), false).unwrap();
        assert_eq!(first.written.len(), RTT_SOURCES.len());
        assert!(first.conflicts.is_empty());
        assert_eq!(std::fs::read(dir.join("SEGGER_RTT.h")).unwrap(), RTT_SOURCES[1].1);

        std::fs::write(dir.join("SEGGER_RTT.h"), b"user edit").unwrap();
        let blocked = export_rtt_sources(dir_str.clone(), false).unwrap();
        assert!(blocked.written.is_empty());
        assert_eq!(blocked.conflicts.len(), RTT_SOURCES.len());
        assert_eq!(std::fs::read(dir.join("SEGGER_RTT.h")).unwrap(), b"user edit");

        let forced = export_rtt_sources(dir_str, true).unwrap();
        assert_eq!(forced.written.len(), RTT_SOURCES.len());
        assert_eq!(std::fs::read(dir.join("SEGGER_RTT.h")).unwrap(), RTT_SOURCES[1].1);

        assert!(export_rtt_sources("relative/dir".into(), false).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
