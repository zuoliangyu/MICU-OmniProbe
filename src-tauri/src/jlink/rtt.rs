//! 独立 SWD 连接使用 SEGGER 的后台 RTT 服务。与寄存器适配器共用 DLL 和独占租约。
use super::{
    probe::{open_native, NativeProbe},
    runtime::{self, Api},
};
use crate::commands::{
    probe::ConnectOptions,
    rtt::{RttChannel, RttConfig},
};
use crate::probe_log::probe_log;
use parking_lot::Mutex;
use probe_rs::{
    config::Target,
    probe::{DebugProbe, WireProtocol},
    rtt::Rtt,
};
use std::{
    ffi::{c_char, c_void, CString},
    ops::Range,
    sync::Arc,
    time::{Duration, Instant},
};

pub(crate) type Slot = Arc<Mutex<Option<NativeRtt>>>;

// 旧轮询线程延迟退出时不能停止新一轮后台接收。
pub(crate) struct Stream {
    pub slot: Slot,
    generation: u64,
}

impl Stream {
    pub fn new(slot: Slot, generation: u64) -> Self {
        Self { slot, generation }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(device) = self.slot.lock().as_mut() {
            if device.active == Some(self.generation) {
                device.stop();
            }
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct Descriptor {
    index: i32,
    direction: u32,
    name: [u8; 32],
    size: u32,
    flags: u32,
}

struct Functions {
    control: unsafe extern "C" fn(i32, *mut c_void) -> i32,
    read: unsafe extern "C" fn(u32, *mut u8, u32) -> i32,
    write: unsafe extern "C" fn(u32, *const u8, u32) -> i32,
    memory: unsafe extern "C" fn(u32, u32, *mut u8) -> i32,
    index: unsafe extern "C" fn(*const c_char) -> i32,
    exec: unsafe extern "C" fn(*const c_char, *mut c_char, i32) -> i32,
    connect: unsafe extern "C" fn() -> i32,
}

impl Functions {
    fn load(api: &Api) -> Option<Self> {
        // RTT 专用符号均为可选项，缺失不影响原有 DAP 路径。
        unsafe {
            Some(Self {
                control: api.optional(b"JLINK_RTTERMINAL_Control\0")?,
                read: api.optional(b"JLINK_RTTERMINAL_Read\0")?,
                write: api.optional(b"JLINK_RTTERMINAL_Write\0")?,
                memory: api.optional(b"JLINKARM_ReadMem\0")?,
                index: api.optional(b"JLINKARM_DEVICE_GetIndex\0")?,
                exec: api.optional(b"JLINKARM_ExecCommand\0")?,
                connect: api.optional(b"JLINKARM_Connect\0")?,
            })
        }
    }
}

pub(crate) struct NativeRtt {
    _probe: NativeProbe,
    api: Functions,
    pub options: ConnectOptions,
    ram: Vec<Range<u64>>,
    active: Option<u64>,
    pub config: Option<RttConfig>,
    cursor: (usize, u64),
    searched: bool,
}

impl NativeRtt {
    pub fn open(serial: u32, options: &ConnectOptions, target: &Target) -> Result<Self, String> {
        let mut ram = target
            .memory_map
            .iter()
            .filter_map(|m| m.as_ram_region())
            .filter(|r| !r.is_alias && !r.range.is_empty() && r.range.end <= 1 << 32)
            .map(|r| r.range.clone())
            .collect::<Vec<_>>();
        ram.sort_by_key(|r| match r.start {
            0x20000000 | 0x24000000 => 0,
            _ => 1,
        });
        Self::connect(runtime::load()?, serial, options, ram)
    }

    pub(super) fn connect(
        library: Arc<Api>,
        serial: u32,
        options: &ConnectOptions,
        ram: Vec<Range<u64>>,
    ) -> Result<Self, String> {
        let api = Functions::load(&library).ok_or("运行库缺少原生 RTT 接口")?;
        let mut probe = open_native(serial, library)?;
        // probe-rs 的 STM32 封装名称可能以小写 x 结尾。只接受 DLL 设备表中存在的名称。
        let name = options.target.as_str();
        let stm32_name = name.strip_suffix("Tx").filter(|s| s.starts_with("STM32"));
        let device = [name, name.trim_end_matches('x')]
            .into_iter()
            .chain(stm32_name)
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)))
            .filter_map(|s| CString::new(s).ok())
            .find(|s| unsafe { (api.index)(s.as_ptr()) > 0 })
            .ok_or("J-Link 不识别当前型号")?;
        let command = CString::new(format!("Device = {}", device.to_string_lossy())).unwrap();
        let mut error = [0 as c_char; 256];
        if unsafe { (api.exec)(command.as_ptr(), error.as_mut_ptr(), error.len() as i32) } < 0 || error[0] != 0 {
            return Err("设置 J-Link 芯片失败".into());
        }
        probe.select_protocol(WireProtocol::Swd).map_err(|e| e.to_string())?;
        probe
            .set_speed(options.clock_speed.unwrap_or(1_000_000) / 1000)
            .map_err(|e| e.to_string())?;
        if unsafe { (api.connect)() } < 0 {
            return Err("连接 J-Link 目标失败".into());
        }
        Ok(Self {
            _probe: probe,
            api,
            options: options.clone(),
            ram,
            active: None,
            config: None,
            cursor: (0, 0),
            searched: false,
        })
    }

    pub fn stop(&mut self) {
        if self.active.take().is_some() {
            unsafe {
                (self.api.control)(1, std::ptr::null_mut());
            }
        }
        self.config = None;
    }

    fn channels(&self, mut direction: u32) -> Option<Vec<RttChannel>> {
        let count = unsafe { (self.api.control)(3, std::ptr::addr_of_mut!(direction).cast()) };
        if !(0..=256).contains(&count) {
            return None;
        }
        let mut channels = Vec::new();
        for index in 0..count {
            let mut desc = Descriptor {
                index,
                direction,
                ..Default::default()
            };
            if unsafe { (self.api.control)(2, std::ptr::addr_of_mut!(desc).cast()) } < 0 {
                return None;
            }
            if desc.size == 0 {
                continue;
            }
            let len = desc.name.iter().position(|b| *b == 0).unwrap_or(desc.name.len());
            channels.push(RttChannel {
                index: index as usize,
                name: String::from_utf8_lossy(&desc.name[..len]).into_owned(),
                buffer_size: desc.size as usize,
            });
        }
        Some(channels)
    }

    fn memory(&self, address: u64, data: &mut [u8]) -> bool {
        if !self
            .ram
            .iter()
            .any(|r| r.contains(&address) && address + data.len() as u64 <= r.end)
        {
            return false;
        }
        let trace = self.config.is_none();
        if trace {
            probe_log!("J-Link 读取 RAM 0x{address:08X} 长度={}", data.len());
        }
        let start = Instant::now();
        let count = unsafe { (self.api.memory)(address as u32, data.len() as u32, data.as_mut_ptr()) };
        if trace {
            probe_log!("J-Link 返回 0x{address:08X} 结果={count} {:?}", start.elapsed());
        }
        count == data.len() as i32
    }

    // Cortex-M 的 RTT 头和第一个上行描述符；拒绝越界、被覆盖或尚未初始化的旧地址。
    pub fn valid(&self, address: u64) -> bool {
        let mut bytes = [0; 48];
        if !self.memory(address, &mut bytes) || bytes[..16] != Rtt::RTT_ID {
            return false;
        }
        let word = |n| u32::from_le_bytes(bytes[n..n + 4].try_into().unwrap());
        (1..=256).contains(&word(16))
            && word(20) <= 256
            && word(28) != 0
            && word(32) > 1
            && word(36) < word(32)
            && word(40) < word(32)
    }

    pub fn discovering(&self) -> bool {
        !self.searched
    }

    // DLL 的自动查找不返回地址。每轮最多补读一小块，避免阻塞首包；
    // 有已知地址时只在空闲期间检查其他带数据的控制块。
    pub fn next_candidate(&mut self, pending_only: bool) -> Option<u64> {
        let (index, offset) = self.cursor;
        let range = self.ram.get(index)?;
        let base = range.start + offset;
        let len = (range.end - base).min(4096 + 16) as usize;
        self.cursor = if base + len as u64 >= range.end {
            ((index + 1) % self.ram.len(), 0)
        } else {
            (index, offset + 4096)
        };
        let mut bytes = [0u8; 4096 + 16];
        if !self.memory(base, &mut bytes[..len]) {
            self.cursor = ((index + 1) % self.ram.len(), 0);
            self.searched |= self.cursor == (0, 0);
            return None;
        }
        self.searched |= self.cursor == (0, 0);
        for offset in crate::commands::rtt::control_block_offsets(&bytes[..len]) {
            let addr = base + offset as u64;
            if !self.valid(addr) {
                continue;
            }
            let Some(config) = &self.config else {
                return Some(addr);
            };
            if config.control_block_address == Some(addr) {
                continue;
            }
            let mut header = [0; 48];
            if !self.memory(addr, &mut header) {
                continue;
            }
            let word = |i| u32::from_le_bytes(header[i..i + 4].try_into().unwrap());
            if pending_only {
                if word(36) != word(40) {
                    return Some(addr);
                }
            } else if config
                .up_channels
                .first()
                .is_some_and(|ch| ch.index == 0 && ch.buffer_size == word(32) as usize)
            {
                return Some(addr);
            }
        }
        None
    }

    pub fn start(
        &mut self,
        generation: u64,
        cached: Option<u64>,
        current: impl Fn() -> bool,
    ) -> Result<RttConfig, String> {
        self.stop();
        self.cursor = (0, 0);
        self.searched = false;
        let hint = cached.filter(|a| self.valid(*a));
        for attempt in 0..3 {
            if !current() {
                break;
            }
            let (address, label) = match attempt {
                0 if hint.is_none() => continue,
                0 => (hint, "J-Link 原生 RTT（缓存地址）"),
                1 => (None, "J-Link 原生 RTT（自动查找）"),
                _ => {
                    // DLL 的默认搜索范围不一定覆盖 H7 的所有 RAM。先用批量读取补查，
                    // 避免直接回到逐寄存器的传输路径。
                    let mut found = None;
                    while current() {
                        found = self.next_candidate(false);
                        if found.is_some() || self.cursor == (0, 0) {
                            break;
                        }
                    }
                    if found.is_none() || !current() {
                        break;
                    }
                    (found, "J-Link 原生 RTT（分块查找）")
                }
            };
            let mut params = [address.unwrap_or_default() as u32, 0, 0, 0];
            let ptr = if address.is_some() {
                params.as_mut_ptr().cast()
            } else {
                std::ptr::null_mut()
            };
            if !current() {
                break;
            }
            probe_log!("RTT #{generation} {label} 启动 地址={address:X?}");
            let result = unsafe { (self.api.control)(0, ptr) };
            probe_log!("RTT #{generation} J-Link START 返回 {result}");
            if result < 0 {
                if address.is_none() {
                    break;
                }
                continue;
            }
            self.active = Some(generation);
            let timeout = Duration::from_millis(if address.is_some() { 350 } else { 1800 });
            let start = Instant::now();
            while current() && start.elapsed() < timeout {
                if let Some(up) = self.channels(0).filter(|channels| !channels.is_empty()) {
                    if let Some(down) = self.channels(1) {
                        let config = RttConfig {
                            up_channels: up,
                            down_channels: down,
                            control_block_address: address,
                            located_by: label.into(),
                            session_source: "rtt".into(),
                        };
                        self.config = Some(config.clone());
                        return Ok(config);
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            self.stop();
        }
        Err("J-Link 原生 RTT 未找到可用通道".into())
    }

    pub fn read(&self, index: usize, data: &mut [u8]) -> Result<usize, String> {
        let count = unsafe { (self.api.read)(index as u32, data.as_mut_ptr(), data.len() as u32) };
        if count as usize > data.len() {
            return Err(format!("J-Link RTT 读取失败 ({count})"));
        }
        Ok(count as usize)
    }

    pub fn write(&self, index: usize, data: &[u8]) -> Result<usize, String> {
        let count = unsafe { (self.api.write)(index as u32, data.as_ptr(), data.len() as u32) };
        if count as usize > data.len() {
            return Err(format!("J-Link RTT 写入失败 ({count})"));
        }
        Ok(count as usize)
    }
}

impl Drop for NativeRtt {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
pub(super) fn check_mock(api: Arc<Api>) {
    let options = ConnectOptions {
        probe_identifier: "jlink:123".into(),
        target: "STM32H743ZITx".into(),
        interface_type: crate::state::InterfaceType::Swd,
        connect_mode: crate::state::ConnectMode::Normal,
        clock_speed: Some(1_000_000),
    };
    let ram = std::iter::once(0x2400_0000..0x2408_0000).collect();
    let mut device = NativeRtt::connect(api, 123, &options, ram).unwrap();
    let config = device.start(1, Some(0x2400_0800), || true).unwrap();
    assert_eq!(config.control_block_address, None);
    assert_eq!(config.up_channels.len(), 2);
    assert_eq!(config.down_channels[0].buffer_size, 16);
    assert_eq!(config.up_channels[1].name, "Log");
    let address = device.next_candidate(false);
    assert_eq!(address, Some(0x2400_0040));
    let config = device.start(2, address, || true).unwrap();
    assert_eq!(config.control_block_address, address);
    let mut bytes = [0; 8];
    assert_eq!(device.read(1, &mut bytes).unwrap(), 1);
    assert_eq!(bytes[0], b'B');
    assert_eq!(device.write(0, b"abc").unwrap(), 2);
    device.stop();
    assert!(device.read(0, &mut bytes).is_err());
    assert!(device.start(3, None, || false).is_err());
}
