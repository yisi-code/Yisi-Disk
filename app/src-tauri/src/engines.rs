//! 管理引擎进程：每个任务一个引擎，经 stdin / stdout 走 JSON-RPC；引擎的通知转成界面事件。

mod image;
mod partitions;

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tauri::{AppHandle, Emitter};
use yisi_broker::protocol::{physical_drive_path, volume_path};
use yisi_engine::protocol::{
    BROWSE_OPEN, BrowseOpened, BrowseParams, CANCEL, CANCEL_SCAN, CANCELLED, CAPABILITIES,
    CARVE_EXTRACT, CARVE_START, CHECKPOINT, COMPLETED, COPIED, COPY_FILES, Capabilities,
    CarveParams, CarveStarted, CopyItem, CopyParams, CopyStarted, DiskList, ExtractItem,
    ExtractParams, FAILED, FOUND, FileFragment, FileListPage, FilePreview, FileTypeList, FoundFile,
    HEARTBEAT, IMAGING, JobRef, LIST_DISKS, LIST_FILE_TYPES, LIST_FILES, LOG, ListFilesParams,
    PARTIAL_SUFFIX, PARTITIONS, PAUSE, PREVIEW_FILE, PREVIEW_FS_FILE, PREVIEW_RANGE, PROGRESS,
    PartitionRef, PreviewFsParams, PreviewParams, PreviewRangeParams, READ_SCAN, READING, RESUME,
    ReadScanParams, SCAN_DELETED, ScanParams, ScanResult, ShowFilter, Source, error_code,
};

use crate::carve_history::{CarveHistory, CarveRecord, CarveRecorder, CarveStatus};
use crate::record_file::now_ms;
use yisi_engine::protocol::{BootCopy, BootDiagnosis, DIAGNOSE_BOOT, DiagnoseBootParams};
use yisi_engine::protocol::{BootFix, BootSectorPlan, PLAN_BOOT_SECTOR, PlanBootSectorParams};
use yisi_engine::protocol::{
    ClusterRun, FatRating, FsFix, FsFixPlan, MftFix, MftPlan, PLAN_FS_FIX, PLAN_MFT,
    PLAN_PARTITION_TABLE, PartitionTableFix, PartitionTablePlan, PlanFsFixParams, PlanMftParams,
    PlanPartitionTableParams, RATE_FAT_COPIES, RateFatCopiesParams, SAVE_LOST, SCAN_FREE,
    SaveLostParams, ScanFreeParams,
};

mod fs_check;

pub use fs_check::save_report as save_fs_check_report;
pub use image::ImagePlan;

use crate::broker::BrokerSession;
use yisi_rpc::{
    ErrorObject, FrameError, Id, MAX_ENGINE_OUTPUT_LEN, Message, Request, read_message_limited,
    write_message,
};

/// 发给界面的事件名，载荷是 [`JobEvent`]。
pub const JOB_EVENT: &str = "job-event";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// 打开分区表、列目录、预览可能要读很多数据（十万级的目录、慢速的 USB 盘），等得久一些。
const BROWSE_TIMEOUT: Duration = Duration::from_secs(120);
/// 生成文件系统修复的计划要把分区检查两遍（生成、预演），大分区要等很久。
const FS_FIX_TIMEOUT: Duration = Duration::from_secs(3600);
/// 扫描 MFT 有进度、可以随时停下，不设实际的上限（大盘、慢盘、读错误重试都可能很久）。
const SCAN_TIMEOUT: Duration = Duration::from_secs(24 * 3600);
/// 引擎每 2 秒一次心跳，超过这么久没有心跳就标为无响应。
const UNRESPONSIVE_AFTER: Duration = Duration::from_secs(10);
/// 发出取消后等这么久，引擎还没退出就强制结束它。
const CANCEL_GRACE: Duration = Duration::from_secs(5);
/// 镜像文件不记录扇区大小：旁边没有坏区图（或坏区图里没记）时按最常见的 512 字节处理。
pub(crate) const IMAGE_SECTOR_SIZE: u32 = 512;
/// 坏区图的头几行在开头，只读这么多。
const MAP_HEAD_BYTES: u64 = 4096;

/// raw 镜像按多大的扇区打开：本程序做的镜像旁边有坏区图，里面记着源的扇区大小（4 KiB 扇区的盘做的镜像要按 4096 打开），
/// 其他按 [`IMAGE_SECTOR_SIZE`]。读源、生成与执行写入计划都按这一个函数。E01 自己记着扇区大小，引擎打开时用它记的，
/// 不看这里（E01 也不能写）。
pub(crate) fn image_sector_size(image_path: &Path) -> u32 {
    let Ok(file) = std::fs::File::open(yisi_io::map_path(image_path)) else {
        return IMAGE_SECTOR_SIZE;
    };
    let mut head = Vec::new();
    if file.take(MAP_HEAD_BYTES).read_to_end(&mut head).is_err() {
        return IMAGE_SECTOR_SIZE;
    }
    yisi_io::recorded_sector_size(&String::from_utf8_lossy(&head)).unwrap_or(IMAGE_SECTOR_SIZE)
}
/// 磁盘代理只接受 1 到 3 位数字的磁盘编号。
/// Windows 的 `CREATE_NO_WINDOW`：引擎是控制台程序，不弹出控制台窗口。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 返回给界面的错误：`code` 由界面翻译成当前语言，`detail` 是附带的技术细节。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostError {
    pub code: &'static str,
    pub detail: String,
}

impl HostError {
    pub(crate) fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

/// 界面选定的源：镜像文件、按编号指定的物理磁盘，或按盘符指定的卷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Target {
    Image {
        path: String,
    },
    #[serde(rename_all = "camelCase")]
    Disk {
        disk_number: u32,
    },
    Volume {
        letter: String,
    },
}

impl Target {
    /// 物理磁盘的编号、卷的盘符要是代理接受的样子，免得启动引擎后才被代理拒绝。
    fn validate(&self) -> Result<(), HostError> {
        match self {
            Self::Disk { disk_number } => disk_path(*disk_number).map(|_| ()),
            Self::Volume { letter } => volume_device(letter).map(|_| ()),
            Self::Image { .. } => Ok(()),
        }
    }
}

/// 任务事件的旁听者：事件发给界面之前先交给它（深度恢复用它记扫描记录，见 `carve_history`）。
/// 在读引擎输出的线程里调用，同一任务的事件按引擎发出的顺序到达；引擎没发终结事件就退出时，宿主补发的那个也会到。
pub trait JobObserver: Send + Sync {
    fn event(&self, kind: &str, data: &Value);
}

/// 发给界面的任务事件。`kind` 为 progress、found、copied、imaging、reading、log、completed、failed、cancelled、
/// unresponsive、responsive。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobEvent {
    pub job_id: String,
    pub kind: &'static str,
    pub data: Value,
}

#[derive(Default)]
pub struct Engines {
    /// 正在运行的任务，键是界面分配的任务 ID。
    jobs: Arc<Mutex<HashMap<String, Arc<EngineProcess>>>>,
    /// 本次运行里启动过的深度恢复任务各自的输出目录，任务结束后仍保留，供预览和打开恢复出的文件。
    recovered_dirs: Mutex<HashMap<String, PathBuf>>,
    /// 本次运行里启动过的复制任务各自的输出目录，供打开、在文件夹中显示复制出的文件。
    copied_dirs: Mutex<HashMap<String, PathBuf>>,
    /// 本次运行里启动过的深度恢复任务各自的源：只扫描时，预览和保存都要回到这个源上读。
    carve_targets: Mutex<HashMap<String, Target>>,
}

impl Engines {
    /// 有没有正在运行的任务（程序内更新要等任务都结束）。
    pub fn is_busy(&self) -> bool {
        !lock(&self.jobs).is_empty()
    }

    pub fn capabilities(&self) -> Result<Capabilities, HostError> {
        query(CAPABILITIES)
    }

    /// 列出物理磁盘：引擎只查询设备属性、不读磁盘内容，不需要管理员权限。
    pub fn list_disks(&self) -> Result<DiskList, HostError> {
        query(LIST_DISKS)
    }

    pub fn file_types(&self) -> Result<FileTypeList, HostError> {
        query(LIST_FILE_TYPES)
    }

    /// 读取扫描（坏道检测）。物理磁盘与卷先启动引擎，再请磁盘代理（必要时弹出 UAC）把只读句柄复制进这个引擎。
    pub fn start_read_scan(
        &self,
        app: AppHandle,
        broker: &BrokerSession,
        job_id: String,
        target: Target,
    ) -> Result<(), HostError> {
        target.validate()?;
        let params_job_id = job_id.clone();
        self.start_job(app, job_id, READ_SCAN, |engine_pid| {
            to_params(&ReadScanParams {
                job_id: params_job_id,
                source: resolve_source(target, broker, engine_pid)?,
            })
        })
        .map(|_| ())
    }

    /// 深度恢复。源为物理磁盘时，引擎在开始前核对输出目录不在这块盘上，否则拒绝（`outputOnSource`）。
    /// 深度恢复：开始一次新的扫描，记进扫描记录（记录 ID 就是任务 ID，`source_label` 是界面给的来源描述）。
    /// 先记下记录再启动引擎，引擎一开始发的通知也能记上；没能启动时撤回记录。
    #[expect(clippy::too_many_arguments, reason = "与界面命令的参数一一对应")]
    pub fn start_carve(
        &self,
        app: AppHandle,
        broker: &BrokerSession,
        history: &Arc<CarveHistory>,
        job_id: String,
        target: Target,
        output_dir: Option<String>,
        extensions: Vec<String>,
        keep_incomplete: bool,
        join_fragments: bool,
        source_label: String,
    ) -> Result<(), HostError> {
        // 磁盘编号不合法时不启动引擎
        target.validate()?;
        validate_job_id(&job_id)?;
        let now = now_ms();
        let record = CarveRecord {
            id: job_id.clone(),
            target: target.clone(),
            source_label,
            extensions: extensions.clone(),
            keep_incomplete,
            join_fragments,
            output_dir: None,
            status: CarveStatus::Running,
            resume_at: 0,
            size: 0,
            files: 0,
            started_at_ms: now,
            updated_at_ms: now,
        };
        history.begin(record.clone())?;
        let observer: Arc<dyn JobObserver> =
            Arc::new(CarveRecorder::new(Arc::clone(history), &record));
        let params_job_id = job_id.clone();
        let source_target = target.clone();
        let started = self.start_job_observed(
            app,
            job_id.clone(),
            CARVE_START,
            REQUEST_TIMEOUT,
            Some(observer),
            |engine_pid| {
                to_params(&CarveParams {
                    job_id: params_job_id,
                    source: resolve_source(target, broker, engine_pid)?,
                    output_dir,
                    extensions: Some(extensions),
                    start_at: 0,
                    continue_dir: None,
                    keep_incomplete,
                    join_fragments,
                })
            },
        );
        let started = started.inspect_err(|_| history.abandon(&job_id, true))?;
        let CarveStarted { output_dir } = from_value(started)?;
        if let Some(output_dir) = &output_dir
            && let Err(error) = history.update(&job_id, |record| {
                record.output_dir = Some(output_dir.clone());
            })
        {
            tracing::warn!(?error, "没能在扫描记录里记下保存位置");
        }
        self.register_carve(&job_id, source_target, output_dir.map(PathBuf::from));
        Ok(())
    }

    /// 接着扫一次停下的扫描（扫描记录 `record_id`）：同样的源与格式，从最后一个检查点接着扫；
    /// 边扫边保存的接着存进上次的目录。找到的文件记进同一条记录。
    pub fn resume_carve(
        &self,
        app: AppHandle,
        broker: &BrokerSession,
        history: &Arc<CarveHistory>,
        job_id: String,
        record_id: &str,
    ) -> Result<(), HostError> {
        let record = history
            .find(record_id)
            .ok_or_else(|| HostError::new("carveRecordNotFound", record_id))?;
        if matches!(record.status, CarveStatus::Running | CarveStatus::Completed) {
            return Err(HostError::new("carveNotResumable", record_id));
        }
        record.target.validate()?;
        validate_job_id(&job_id)?;
        history.resume(record_id)?;
        let observer: Arc<dyn JobObserver> =
            Arc::new(CarveRecorder::new(Arc::clone(history), &record));
        let params_job_id = job_id.clone();
        let target = record.target.clone();
        let started = self.start_job_observed(
            app,
            job_id.clone(),
            CARVE_START,
            REQUEST_TIMEOUT,
            Some(observer),
            |engine_pid| {
                to_params(&CarveParams {
                    job_id: params_job_id,
                    source: resolve_source(target, broker, engine_pid)?,
                    output_dir: None,
                    extensions: Some(record.extensions.clone()),
                    start_at: record.resume_at,
                    continue_dir: record.output_dir.clone(),
                    keep_incomplete: record.keep_incomplete,
                    join_fragments: record.join_fragments,
                })
            },
        );
        started.inspect_err(|_| history.abandon(record_id, false))?;
        let output_dir = record.output_dir.map(PathBuf::from);
        self.register_carve(&job_id, record.target.clone(), output_dir.clone());
        self.register_carve(record_id, record.target, output_dir);
        Ok(())
    }

    /// 打开一条扫描记录：按记录 ID 记下它的源与保存目录（之后预览、另存、打开恢复出的文件都按记录 ID），
    /// 给出记录与找到的文件。
    pub fn open_carve_record(
        &self,
        history: &CarveHistory,
        record_id: &str,
    ) -> Result<(CarveRecord, Vec<FoundFile>), HostError> {
        let record = history
            .find(record_id)
            .ok_or_else(|| HostError::new("carveRecordNotFound", record_id))?;
        let files = history.files(record_id)?;
        self.register_carve(
            record_id,
            record.target.clone(),
            record.output_dir.as_ref().map(PathBuf::from),
        );
        Ok((record, files))
    }

    /// 记下深度恢复任务（或扫描记录）`id` 的源与保存目录：预览、另存要回到源上读，打开恢复出的文件要找目录。
    fn register_carve(&self, id: &str, target: Target, output_dir: Option<PathBuf>) {
        if let Some(output_dir) = output_dir {
            lock(&self.recovered_dirs).insert(id.to_owned(), output_dir);
        }
        lock(&self.carve_targets).insert(id.to_owned(), target);
    }

    /// 预览只扫描、还没保存的文件：另起一个引擎回到扫描任务 `scan_job_id` 的源上读这一段
    /// （由两段拼成的文件按 `fragments` 接起来读）。
    pub fn preview_range(
        &self,
        broker: &BrokerSession,
        scan_job_id: &str,
        offset: u64,
        length: u64,
        fragments: Vec<FileFragment>,
    ) -> Result<FilePreview, HostError> {
        let target = self.carve_target(scan_job_id)?;
        let process = EngineProcess::spawn(None, None, || {})?;
        let result = resolve_source(target, broker, process.pid)
            .and_then(|source| {
                to_params(&PreviewRangeParams {
                    source,
                    offset,
                    length,
                    fragments,
                })
            })
            .and_then(|params| process.request(PREVIEW_RANGE, params, BROWSE_TIMEOUT));
        process.abandon();
        from_value(result?)
    }

    /// 保存只扫描时选中的文件：回到扫描任务 `scan_job_id` 的源上重新读出并校验，写进输出目录。
    /// 之后按这个保存任务的 ID 加文件名打开、在文件夹中显示（与边扫边保存的结果一样）。
    pub fn start_extract(
        &self,
        app: AppHandle,
        broker: &BrokerSession,
        job_id: String,
        scan_job_id: &str,
        items: Vec<ExtractItem>,
        output_dir: Option<String>,
    ) -> Result<(), HostError> {
        let target = self.carve_target(scan_job_id)?;
        validate_job_id(&job_id)?;
        let output_dir = match output_dir {
            Some(dir) => dir,
            None => {
                let dir = open_cache_root()?.join(&job_id);
                self.clean_open_cache(&job_id);
                dir.display().to_string()
            }
        };
        let params_job_id = job_id.clone();
        let started = self.start_job(app, job_id.clone(), CARVE_EXTRACT, |engine_pid| {
            to_params(&ExtractParams {
                job_id: params_job_id,
                source: resolve_source(target, broker, engine_pid)?,
                items,
                output_dir,
            })
        })?;
        let CopyStarted { output_dir } = from_value(started)?;
        lock(&self.recovered_dirs).insert(job_id, PathBuf::from(output_dir));
        Ok(())
    }

    /// 在后台删掉以前为打开、复制而保存的副本，不拖慢这一次保存。跳过 `current` 和还在运行的任务的目录；
    /// 删不掉的（例如还开着）留到下一次。
    fn clean_open_cache(&self, current: &str) {
        let Ok(root) = open_cache_root() else {
            return;
        };
        let jobs = Arc::clone(&self.jobs);
        let current = current.to_owned();
        thread::spawn(move || {
            let Ok(entries) = std::fs::read_dir(&root) else {
                return;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name == current || lock(&jobs).contains_key(&name) {
                    continue;
                }
                let path = entry.path();
                let removed = if path.is_dir() {
                    std::fs::remove_dir_all(&path)
                } else {
                    std::fs::remove_file(&path)
                };
                if let Err(error) = removed {
                    tracing::debug!(path = %path.display(), %error, "打开用的旧副本这次没删掉");
                }
            }
        });
    }

    fn carve_target(&self, scan_job_id: &str) -> Result<Target, HostError> {
        lock(&self.carve_targets)
            .get(scan_job_id)
            .cloned()
            .ok_or_else(|| HostError::new("jobNotFound", scan_job_id))
    }

    /// 深度恢复任务输出目录里的一个文件。只接受一级文件名（恢复时起的、另存为时起的或加了序号的），
    /// 规则见 [`file_in_output`]。
    pub fn recovered_file(&self, job_id: &str, name: &str) -> Result<PathBuf, HostError> {
        file_in_output(&self.recovered_dirs, job_id, name, true).map_err(|error| match error {
            OutputLookup::Invalid => HostError::new("invalidRecoveredName", name),
            OutputLookup::UnknownJob => HostError::new("recoveredNotFound", job_id),
            OutputLookup::NotFound(path) => {
                HostError::new("recoveredNotFound", path.display().to_string())
            }
        })
    }

    /// 由引擎读取并生成预览：图片在引擎里解码，界面只拿到重新编码的缩略图。
    pub fn preview(&self, job_id: &str, name: &str) -> Result<FilePreview, HostError> {
        let path = self.recovered_file(job_id, name)?;
        query_with(
            PREVIEW_FILE,
            to_params(&PreviewParams {
                path: path.display().to_string(),
            })?,
        )
    }

    /// 诊断引导扇区：读分区表和各分区的主备引导扇区。
    pub fn diagnose_boot(
        &self,
        broker: &BrokerSession,
        target: Target,
    ) -> Result<BootDiagnosis, HostError> {
        query_source(broker, target, DIAGNOSE_BOOT, |source| DiagnoseBootParams {
            source,
        })
    }

    /// 生成修复引导扇区的写入计划：读源、重新诊断并预演写入。只读，不写盘。
    pub fn plan_boot_sector(
        &self,
        broker: &BrokerSession,
        target: Target,
        partition: u32,
        fix: BootFix,
    ) -> Result<BootSectorPlan, HostError> {
        query_source(broker, target, PLAN_BOOT_SECTOR, |source| {
            PlanBootSectorParams {
                source,
                partition,
                fix,
            }
        })
    }

    /// 生成改写分区表的写入计划：读源、核对并预演写入。只读，不写盘。
    pub fn plan_partition_table(
        &self,
        broker: &BrokerSession,
        target: Target,
        fix: PartitionTableFix,
    ) -> Result<PartitionTablePlan, HostError> {
        query_source(broker, target, PLAN_PARTITION_TABLE, |source| {
            PlanPartitionTableParams { source, fix }
        })
    }

    /// 生成 `$MFT` 与 `$MFTMirr` 互相修复的写入计划。只读，不写盘。
    pub fn plan_mft(
        &self,
        broker: &BrokerSession,
        target: Target,
        partition: PartitionRef,
        fix: MftFix,
    ) -> Result<MftPlan, HostError> {
        query_source(broker, target, PLAN_MFT, |source| PlanMftParams {
            source,
            partition,
            fix,
        })
    }

    /// 生成文件系统修复（FAT、exFAT）的写入计划。只读，不写盘；要把分区检查两遍，最多等一小时。
    /// `bad_clusters` 是读空闲簇时读不出的簇（修坏簇时用，引擎再读一次核对）。
    pub fn plan_fs_fix(
        &self,
        broker: &BrokerSession,
        target: Target,
        partition: PartitionRef,
        fixes: Vec<FsFix>,
        bad_clusters: Vec<ClusterRun>,
    ) -> Result<FsFixPlan, HostError> {
        query_source_timed(broker, target, PLAN_FS_FIX, FS_FIX_TIMEOUT, |source| {
            PlanFsFixParams {
                source,
                partition,
                fixes,
                bad_clusters,
            }
        })
    }

    /// 两份 FAT 不一致时，两种方向各自修完还剩多少问题（只读；要把分区检查三遍）。
    pub fn rate_fat_copies(
        &self,
        broker: &BrokerSession,
        target: Target,
        partition: PartitionRef,
    ) -> Result<Vec<FatRating>, HostError> {
        query_source_timed(broker, target, RATE_FAT_COPIES, FS_FIX_TIMEOUT, |source| {
            RateFatCopiesParams { source, partition }
        })
    }

    /// 把分区里的空闲簇读一遍，找出读不出的（任务，只读）。结果经任务事件的 completed 送达。
    pub fn start_scan_free(
        &self,
        app: AppHandle,
        broker: &BrokerSession,
        job_id: String,
        target: Target,
        partition: PartitionRef,
    ) -> Result<(), HostError> {
        target.validate()?;
        validate_job_id(&job_id)?;
        let params_job_id = job_id.clone();
        self.start_job_with(app, job_id, SCAN_FREE, FS_FIX_TIMEOUT, |engine_pid| {
            to_params(&ScanFreeParams {
                job_id: params_job_id,
                source: resolve_source(target, broker, engine_pid)?,
                partition,
            })
        })
        .map(|_| ())
    }

    /// 把分区里的丢失簇另存到 `output_dir` 下（任务，只读源）。结果经任务事件的 completed 送达。
    pub fn start_save_lost(
        &self,
        app: AppHandle,
        broker: &BrokerSession,
        job_id: String,
        target: Target,
        partition: PartitionRef,
        output_dir: String,
    ) -> Result<(), HostError> {
        target.validate()?;
        validate_job_id(&job_id)?;
        let params_job_id = job_id.clone();
        self.start_job_with(app, job_id, SAVE_LOST, FS_FIX_TIMEOUT, |engine_pid| {
            to_params(&SaveLostParams {
                job_id: params_job_id,
                source: resolve_source(target, broker, engine_pid)?,
                partition,
                output_dir,
            })
        })
        .map(|_| ())
    }

    /// 浏览分区：引擎读出分区表后一直运行，直到取消（关闭浏览）。物理盘与扫描一样，第一次需要时提权启动磁盘代理。
    /// `boot` 为备份时各分区按备份引导扇区打开。
    pub fn open_browse(
        &self,
        app: AppHandle,
        broker: &BrokerSession,
        job_id: String,
        target: Target,
        boot: BootCopy,
    ) -> Result<BrowseOpened, HostError> {
        target.validate()?;
        let params_job_id = job_id.clone();
        let opened =
            self.start_job_with(app, job_id, BROWSE_OPEN, BROWSE_TIMEOUT, |engine_pid| {
                to_params(&BrowseParams {
                    job_id: params_job_id,
                    source: resolve_source(target, broker, engine_pid)?,
                    boot,
                })
            })?;
        from_value(opened)
    }

    /// 列出浏览中的一个目录的一页。
    pub fn list_files(
        &self,
        job_id: String,
        partition: u32,
        dir: Option<String>,
        offset: u32,
        limit: u32,
    ) -> Result<FileListPage, HostError> {
        let params = to_params(&ListFilesParams {
            job_id: job_id.clone(),
            partition,
            dir,
            offset,
            limit,
        })?;
        from_value(
            self.running(&job_id)?
                .request(LIST_FILES, params, BROWSE_TIMEOUT)?,
        )
    }

    /// 预览浏览中的一个文件：与深度恢复的预览一样，图片在引擎里解码，界面只拿到缩略图。
    pub fn preview_fs_file(
        &self,
        job_id: String,
        partition: u32,
        file: String,
    ) -> Result<FilePreview, HostError> {
        let params = to_params(&PreviewFsParams {
            job_id: job_id.clone(),
            partition,
            file,
        })?;
        from_value(
            self.running(&job_id)?
                .request(PREVIEW_FS_FILE, params, BROWSE_TIMEOUT)?,
        )
    }

    /// 找出浏览中的一个分区里已删除的项（NTFS 扫一遍 MFT），扫完才答复；进度经任务事件送到界面。
    pub fn scan_deleted(&self, job_id: String, partition: u32) -> Result<ScanResult, HostError> {
        let params = to_params(&ScanParams {
            job_id: job_id.clone(),
            partition,
        })?;
        from_value(
            self.running(&job_id)?
                .request(SCAN_DELETED, params, SCAN_TIMEOUT)?,
        )
    }

    /// 停下正在进行的扫描；那次扫描答复 `cancelled`。
    pub fn cancel_scan(&self, job_id: String, partition: u32) -> Result<(), HostError> {
        let params = to_params(&ScanParams {
            job_id: job_id.clone(),
            partition,
        })?;
        self.running(&job_id)?
            .request(CANCEL_SCAN, params, REQUEST_TIMEOUT)?;
        Ok(())
    }

    /// 把分区里选中的项复制到另一块盘。源为物理磁盘时，引擎在开始前核对输出目录不在这块盘上。
    /// 不给输出目录时是为打开而复制：存到程序文件夹下 `data` 里的 `open-cache`，同时在后台清掉以前的副本。
    #[expect(clippy::too_many_arguments, reason = "与界面命令的参数一一对应")]
    pub fn start_copy(
        &self,
        app: AppHandle,
        broker: &BrokerSession,
        job_id: String,
        target: Target,
        partition: PartitionRef,
        items: Vec<CopyItem>,
        exclude: Vec<CopyItem>,
        output_dir: Option<String>,
        boot: BootCopy,
        filter: Option<ShowFilter>,
    ) -> Result<(), HostError> {
        target.validate()?;
        validate_job_id(&job_id)?;
        let output_dir = match output_dir {
            Some(dir) => dir,
            None => {
                let dir = open_cache_root()?.join(&job_id);
                self.clean_open_cache(&job_id);
                dir.display().to_string()
            }
        };
        let params_job_id = job_id.clone();
        let started = self.start_job_with(
            app,
            job_id.clone(),
            COPY_FILES,
            BROWSE_TIMEOUT,
            |engine_pid| {
                to_params(&CopyParams {
                    job_id: params_job_id,
                    source: resolve_source(target, broker, engine_pid)?,
                    partition,
                    items,
                    exclude,
                    output_dir,
                    boot,
                    filter,
                })
            },
        )?;
        let CopyStarted { output_dir } = from_value(started)?;
        lock(&self.copied_dirs).insert(job_id, PathBuf::from(output_dir));
        Ok(())
    }

    /// 复制任务输出目录里的一个文件。`path` 是引擎报告的相对路径（以 `/` 分隔），规则见 [`file_in_output`]。
    pub fn copied_file(&self, job_id: &str, path: &str) -> Result<PathBuf, HostError> {
        file_in_output(&self.copied_dirs, job_id, path, false).map_err(|error| match error {
            OutputLookup::Invalid => HostError::new("invalidCopiedPath", path),
            OutputLookup::UnknownJob => HostError::new("copiedNotFound", job_id),
            OutputLookup::NotFound(full) => {
                HostError::new("copiedNotFound", full.display().to_string())
            }
        })
    }

    fn running(&self, job_id: &str) -> Result<Arc<EngineProcess>, HostError> {
        lock(&self.jobs)
            .get(job_id)
            .cloned()
            .ok_or_else(|| HostError::new("jobNotFound", job_id))
    }

    /// 启动引擎并交给它一个任务，返回引擎接下任务时的答复。`params` 拿到引擎的进程 ID，返回任务方法 `method` 的参数。
    fn start_job(
        &self,
        app: AppHandle,
        job_id: String,
        method: &str,
        params: impl FnOnce(u32) -> Result<Value, HostError>,
    ) -> Result<Value, HostError> {
        self.start_job_with(app, job_id, method, REQUEST_TIMEOUT, params)
    }

    /// 同 [`start_job`](Self::start_job)，等引擎接下任务最多 `timeout`。
    fn start_job_with(
        &self,
        app: AppHandle,
        job_id: String,
        method: &str,
        timeout: Duration,
        params: impl FnOnce(u32) -> Result<Value, HostError>,
    ) -> Result<Value, HostError> {
        self.start_job_observed(app, job_id, method, timeout, None, params)
    }

    /// 同 [`start_job_with`](Self::start_job_with)，任务的事件先交给 `observer`。
    fn start_job_observed(
        &self,
        app: AppHandle,
        job_id: String,
        method: &str,
        timeout: Duration,
        observer: Option<Arc<dyn JobObserver>>,
        params: impl FnOnce(u32) -> Result<Value, HostError>,
    ) -> Result<Value, HostError> {
        validate_job_id(&job_id)?;
        if lock(&self.jobs).contains_key(&job_id) {
            return Err(HostError::new("jobExists", job_id));
        }
        let jobs = Arc::clone(&self.jobs);
        let finished_id = job_id.clone();
        let process = EngineProcess::spawn(Some((app, job_id.clone())), observer, move || {
            lock(&jobs).remove(&finished_id);
        })?;
        lock(&self.jobs).insert(job_id.clone(), Arc::clone(&process));

        let started =
            params(process.pid).and_then(|params| process.request(method, params, timeout));
        if started.is_err() {
            // 引擎没接下任务：关闭输入让它退出，并且不再为这个任务发事件
            process.abandon();
            lock(&self.jobs).remove(&job_id);
        }
        started
    }

    /// 暂停或继续任务（目前深度恢复的扫描、丢失分区搜索与文件系统检查可以暂停）。
    pub fn set_paused(&self, job_id: &str, paused: bool) -> Result<(), HostError> {
        let params = serde_json::to_value(JobRef {
            job_id: job_id.to_owned(),
        })
        .map_err(|error| HostError::new("engineProtocol", error.to_string()))?;
        let method = if paused { PAUSE } else { RESUME };
        self.running(job_id)?
            .request(method, params, REQUEST_TIMEOUT)?;
        Ok(())
    }

    /// 取消全部正在运行的任务。界面重新加载（例如按了 F5）后不再认得以前的任务，留着只会一直占着源盘。
    pub fn cancel_all(&self) {
        let job_ids: Vec<String> = lock(&self.jobs).keys().cloned().collect();
        for job_id in job_ids {
            if let Err(error) = self.cancel(&job_id) {
                tracing::warn!(%job_id, ?error, "界面重新加载时没能取消任务");
            }
        }
    }

    pub fn cancel(&self, job_id: &str) -> Result<(), HostError> {
        let process = lock(&self.jobs)
            .get(job_id)
            .cloned()
            .ok_or_else(|| HostError::new("jobNotFound", job_id))?;
        process.cancel_requested.store(true, Ordering::Relaxed);
        let params = serde_json::to_value(JobRef {
            job_id: job_id.to_owned(),
        })
        .map_err(|error| HostError::new("engineProtocol", error.to_string()))?;
        process.request(CANCEL, params, REQUEST_TIMEOUT)?;
        thread::spawn(move || {
            let deadline = Instant::now() + CANCEL_GRACE;
            while !process.has_exited() {
                if Instant::now() >= deadline {
                    tracing::warn!("引擎在取消后没有按时退出，强制结束");
                    process.kill();
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        Ok(())
    }
}

struct EngineProcess {
    pid: u32,
    child: Mutex<Child>,
    stdin: Mutex<Option<ChildStdin>>,
    pending: Mutex<HashMap<Id, Sender<Result<Value, ErrorObject>>>>,
    next_id: AtomicU64,
    last_heartbeat: Mutex<Instant>,
    /// 已发出终结事件（或不再需要发），之后不再为这个任务发事件。
    finished: AtomicBool,
    cancel_requested: AtomicBool,
    observer: Option<Arc<dyn JobObserver>>,
}

impl EngineProcess {
    /// 启动引擎。`job` 为界面与任务 ID 时，引擎的通知转成该任务的事件（先交给 `observer`）；`on_exit` 在引擎退出后调用。
    fn spawn(
        job: Option<(AppHandle, String)>,
        observer: Option<Arc<dyn JobObserver>>,
        on_exit: impl FnOnce() + Send + 'static,
    ) -> Result<Arc<Self>, HostError> {
        let path = sibling_program("yisi-engine", "engineNotFound")?;
        let mut command = Command::new(&path);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command.spawn().map_err(|error| {
            HostError::new("engineStart", format!("{}：{error}", path.display()))
        })?;
        let pid = child.id();
        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| HostError::new("engineStart", "拿不到引擎的标准输出"))?;

        let process = Arc::new(Self {
            pid,
            child: Mutex::new(child),
            stdin: Mutex::new(stdin),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(0),
            last_heartbeat: Mutex::new(Instant::now()),
            finished: AtomicBool::new(job.is_none()),
            cancel_requested: AtomicBool::new(false),
            observer,
        });
        if let Some((app, job_id)) = &job {
            spawn_watchdog(Arc::clone(&process), app.clone(), job_id.clone());
        }
        let reader = Arc::clone(&process);
        thread::spawn(move || {
            reader.read_loop(stdout, job.as_ref());
            on_exit();
        });
        Ok(process)
    }

    fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, HostError> {
        let id = Id::Number(self.next_id.fetch_add(1, Ordering::Relaxed) + 1);
        let (sender, receiver) = mpsc::channel();
        lock(&self.pending).insert(id.clone(), sender);
        let message = Message::Request(Request::new(id.clone(), method, params));
        let written = match lock(&self.stdin).as_mut() {
            Some(stdin) => write_message(stdin, &message).map_err(|error| error.to_string()),
            None => Err("引擎的输入已关闭".to_owned()),
        };
        if let Err(detail) = written {
            lock(&self.pending).remove(&id);
            return Err(HostError::new("engineIo", detail));
        }
        match receiver.recv_timeout(timeout) {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(error)) => Err(HostError::new(engine_error_code(error.code), error.message)),
            Err(RecvTimeoutError::Timeout) => {
                lock(&self.pending).remove(&id);
                Err(HostError::new("engineTimeout", method))
            }
            Err(RecvTimeoutError::Disconnected) => Err(HostError::new("engineExited", method)),
        }
    }

    /// 不再为这个引擎发任务事件，并关闭它的输入；没有任务的引擎读到输入结束后自行退出。
    fn abandon(&self) {
        self.finished.store(true, Ordering::Relaxed);
        lock(&self.stdin).take();
    }

    fn has_exited(&self) -> bool {
        matches!(lock(&self.child).try_wait(), Ok(Some(_)))
    }

    fn kill(&self) {
        if let Err(error) = lock(&self.child).kill() {
            tracing::warn!(%error, "无法结束引擎进程");
        }
    }

    fn read_loop(&self, mut stdout: ChildStdout, job: Option<&(AppHandle, String)>) {
        loop {
            match read_message_limited(&mut stdout, MAX_ENGINE_OUTPUT_LEN) {
                Ok(Message::Response(response)) => {
                    if let Some(waiter) = lock(&self.pending).remove(&response.id) {
                        let _ = waiter.send(response.outcome);
                    }
                }
                Ok(Message::Notification(notification)) if notification.method == HEARTBEAT => {
                    *lock(&self.last_heartbeat) = Instant::now();
                }
                Ok(Message::Notification(notification)) => {
                    if let Some((app, job_id)) = job {
                        self.forward(app, job_id, &notification.method, notification.params);
                    }
                }
                // 引擎不向宿主发请求
                Ok(Message::Request(_)) => {}
                Err(FrameError::Closed) => break,
                Err(error) => {
                    tracing::warn!(%error, "读取引擎消息失败");
                    break;
                }
            }
        }

        // 引擎关闭了输出：让还在等答复的请求立即失败，再等进程退出、取退出码
        lock(&self.pending).clear();
        let exit_code = self.wait_for_exit();
        if let Some((app, job_id)) = job
            && !self.finished.swap(true, Ordering::Relaxed)
        {
            // 引擎没有发出终结事件就退出了：取消后被强制结束算取消，否则算失败
            let (kind, data) = if self.cancel_requested.load(Ordering::Relaxed) {
                ("cancelled", json!({ "forced": true }))
            } else {
                (
                    "failed",
                    json!({ "reason": "engineExited", "exitCode": exit_code }),
                )
            };
            self.observe(kind, &data);
            emit(app, job_id, kind, data);
        }
    }

    fn observe(&self, kind: &str, data: &Value) {
        if let Some(observer) = &self.observer {
            observer.event(kind, data);
        }
    }

    fn forward(&self, app: &AppHandle, job_id: &str, method: &str, params: Value) {
        if self.finished.load(Ordering::Relaxed) {
            return;
        }
        let kind = match method {
            PROGRESS => "progress",
            FOUND => "found",
            CHECKPOINT => "checkpoint",
            COPIED => "copied",
            IMAGING => "imaging",
            PARTITIONS => "partitions",
            READING => "reading",
            LOG => "log",
            COMPLETED => "completed",
            FAILED => "failed",
            CANCELLED => "cancelled",
            other => {
                tracing::debug!(method = other, "忽略未知的引擎通知");
                return;
            }
        };
        if params.get("jobId").and_then(Value::as_str) != Some(job_id) {
            tracing::warn!(method, "通知里的任务 ID 不符，已忽略");
            return;
        }
        if matches!(kind, "completed" | "failed" | "cancelled") {
            self.finished.store(true, Ordering::Relaxed);
        }
        let mut data = params;
        if let Some(object) = data.as_object_mut() {
            object.remove("jobId");
        }
        self.observe(kind, &data);
        emit(app, job_id, kind, data);
    }

    /// 输出已关闭，进程随后就会退出；最多等 5 秒，仍未退出就结束它。
    fn wait_for_exit(&self) -> Option<i32> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            // 先取结果、释放锁，下面的 kill 还要再拿同一把锁
            let state = lock(&self.child).try_wait();
            match state {
                Ok(Some(status)) => return status.code(),
                Ok(None) if Instant::now() < deadline => {}
                Ok(None) | Err(_) => {
                    self.kill();
                    return None;
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// 每秒检查一次心跳：超时发 unresponsive，恢复后发 responsive。
fn spawn_watchdog(process: Arc<EngineProcess>, app: AppHandle, job_id: String) {
    thread::spawn(move || {
        let mut reported = false;
        while !process.finished.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_secs(1));
            let silent = lock(&process.last_heartbeat).elapsed();
            if silent >= UNRESPONSIVE_AFTER && !reported {
                reported = true;
                emit(
                    &app,
                    &job_id,
                    "unresponsive",
                    json!({ "silentSeconds": silent.as_secs() }),
                );
            } else if silent < UNRESPONSIVE_AFTER && reported {
                reported = false;
                emit(&app, &job_id, "responsive", json!({}));
            }
        }
    });
}

fn emit(app: &AppHandle, job_id: &str, kind: &'static str, data: Value) {
    let event = JobEvent {
        job_id: job_id.to_owned(),
        kind,
        data,
    };
    if let Err(error) = app.emit(JOB_EVENT, event) {
        tracing::warn!(%error, "无法向界面发送任务事件");
    }
}

/// 镜像直接给出路径；物理盘请磁盘代理把只读句柄复制进引擎（第一次需要时提权启动代理）。
fn resolve_source(
    target: Target,
    broker: &BrokerSession,
    engine_pid: u32,
) -> Result<Source, HostError> {
    match target {
        Target::Image { path } => Ok(Source::Image {
            sector_size: image_sector_size(Path::new(&path)),
            path,
        }),
        Target::Disk { disk_number } => Ok(Source::Disk {
            handle: broker.open_disk(&disk_path(disk_number)?, engine_pid)?,
        }),
        Target::Volume { letter } => {
            let path = volume_device(&letter)?;
            Ok(Source::Volume {
                handle: broker.open_disk(&path, engine_pid)?,
                letter,
            })
        }
    }
}

/// 卷的设备路径 `\\.\C:`；盘符要是一个英文字母（规则在 `yisi_io`，代理用同一份核对）。
fn volume_device(letter: &str) -> Result<String, HostError> {
    let mut chars = letter.chars();
    match (chars.next(), chars.next()) {
        (Some(first), None) => volume_path(first),
        _ => None,
    }
    .ok_or_else(|| HostError::new("invalidDisk", letter.to_owned()))
}

/// 磁盘代理只接受 `\\.\PhysicalDriveN` 形式的路径（规则在 `yisi_io`，代理用同一份核对）。
fn disk_path(disk_number: u32) -> Result<String, HostError> {
    physical_drive_path(disk_number)
        .ok_or_else(|| HostError::new("invalidDisk", disk_number.to_string()))
}

fn to_params(params: &impl Serialize) -> Result<Value, HostError> {
    serde_json::to_value(params)
        .map_err(|error| HostError::new("engineProtocol", error.to_string()))
}

/// 另起一个引擎，对 `target` 发一次只读查询（诊断、生成写入计划），答复后引擎退出。物理盘第一次需要时提权启动磁盘代理。
fn query_source<P: Serialize, T: DeserializeOwned>(
    broker: &BrokerSession,
    target: Target,
    method: &str,
    params: impl FnOnce(Source) -> P,
) -> Result<T, HostError> {
    query_source_timed(broker, target, method, BROWSE_TIMEOUT, params)
}

/// 同 [`query_source`]，最多等 `timeout`。
fn query_source_timed<P: Serialize, T: DeserializeOwned>(
    broker: &BrokerSession,
    target: Target,
    method: &str,
    timeout: Duration,
    params: impl FnOnce(Source) -> P,
) -> Result<T, HostError> {
    target.validate()?;
    let process = EngineProcess::spawn(None, None, || {})?;
    let result = resolve_source(target, broker, process.pid)
        .and_then(|source| to_params(&params(source)))
        .and_then(|params| process.request(method, params, timeout));
    process.abandon();
    from_value(result?)
}

/// 引擎的错误码对应的界面错误码；没有专门文案的统一为 `engineRejected`。
fn engine_error_code(code: i64) -> &'static str {
    match code {
        error_code::SOURCE_UNAVAILABLE => "sourceUnavailable",
        error_code::OUTPUT_UNAVAILABLE => "outputUnavailable",
        error_code::OUTPUT_ON_SOURCE => "outputOnSource",
        error_code::PREVIEW_UNAVAILABLE => "previewUnavailable",
        error_code::FS_UNAVAILABLE => "fsUnavailable",
        error_code::IMAGE_EXISTS => "imageExists",
        error_code::IMAGE_MISMATCH => "imageMismatch",
        error_code::PLAN_NOT_APPLICABLE => "planNotApplicable",
        error_code::PLAN_UNAVAILABLE => "planUnavailable",
        error_code::PLAN_READ_ERRORS => "planReadErrors",
        _ => "engineRejected",
    }
}

/// 临时启动一个引擎发一次查询，查完关闭它的输入，引擎随即退出。
fn query<T: DeserializeOwned>(method: &str) -> Result<T, HostError> {
    query_with(method, Value::Null)
}

fn query_with<T: DeserializeOwned>(method: &str, params: Value) -> Result<T, HostError> {
    let process = EngineProcess::spawn(None, None, || {})?;
    let result = process.request(method, params, REQUEST_TIMEOUT);
    process.abandon();
    from_value(result?)
}

fn from_value<T: DeserializeOwned>(value: Value) -> Result<T, HostError> {
    serde_json::from_value(value)
        .map_err(|error| HostError::new("engineProtocol", error.to_string()))
}

/// 可执行与脚本类文件不交给系统打开，答复 `executableBlocked`（`detail` 是界面传来的名字或路径）。
/// 另存为时可以改名，改成可执行类型的同样不打开；深度恢复与复制出的文件共用。
pub fn refuse_executable(path: &Path, detail: &str) -> Result<(), HostError> {
    if is_executable_type(path) {
        Err(HostError::new("executableBlocked", detail))
    } else {
        Ok(())
    }
}

/// 双击就会被系统直接运行、或会改系统设置的文件类型。找回的文件来路不明，这些类型不交给系统打开，
/// 只能「在文件夹中显示」。
fn is_executable_type(path: &Path) -> bool {
    const EXECUTABLE: &[&str] = &[
        "exe",
        "com",
        "scr",
        "pif",
        "cpl",
        "msi",
        "msp",
        "msc",
        "bat",
        "cmd",
        "ps1",
        "psm1",
        "psd1",
        "vbs",
        "vbe",
        "js",
        "jse",
        "wsf",
        "wsh",
        "ws",
        "hta",
        "lnk",
        "url",
        "scf",
        "reg",
        "inf",
        "jar",
        "chm",
        "application",
        "appref-ms",
        "gadget",
        "settingcontent-ms",
        "library-ms",
    ];
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| EXECUTABLE.contains(&extension.to_ascii_lowercase().as_str()))
}

/// 程序所在的文件夹：引擎、代理与宿主放在一起。
pub(crate) fn program_dir() -> std::io::Result<PathBuf> {
    let host = std::env::current_exe()?;
    host.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| std::io::Error::other(format!("{} 没有上一级目录", host.display())))
}

/// 程序写的东西只放在程序文件夹下的 `data` 里：做过的镜像、写盘记录与备份、为打开存的副本、界面（WebView2）的缓存。
/// 不往系统的 AppData 写，写不进去时也不换地方。
pub(crate) fn data_dir() -> std::io::Result<PathBuf> {
    Ok(program_dir()?.join("data"))
}

/// 引擎、代理与宿主程序放在同一目录；找不到时返回错误码 `missing_code`。
pub(crate) fn sibling_program(
    stem: &str,
    missing_code: &'static str,
) -> Result<PathBuf, HostError> {
    let dir = program_dir().map_err(|error| HostError::new(missing_code, error.to_string()))?;
    let path = dir.join(format!("{stem}{}", std::env::consts::EXE_SUFFIX));
    if path.is_file() {
        Ok(path)
    } else {
        Err(HostError::new(missing_code, path.display().to_string()))
    }
}

/// 任务 ID 由界面生成（UUID），宿主只接受字母、数字和连字符。
fn validate_job_id(job_id: &str) -> Result<(), HostError> {
    let valid = (1..=64).contains(&job_id.len())
        && job_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
    if valid {
        Ok(())
    } else {
        Err(HostError::new("invalidJobId", job_id))
    }
}

/// 一级普通名字：不含路径分隔符与 `:`（Windows 上 `a.jpg:x` 指向文件的备用数据流），不是 `.`、`..`。
fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 1024
        && !name.contains(['/', '\\', ':', '\0'])
        && matches!(
            Path::new(name).components().collect::<Vec<_>>().as_slice(),
            [Component::Normal(_)]
        )
}

/// [`file_in_output`] 找不到时的原因。
#[derive(Debug, PartialEq, Eq)]
enum OutputLookup {
    /// 路径不合规矩（先查这一项，不合规矩的不去碰磁盘）。
    Invalid,
    /// 没有这个任务的输出目录。
    UnknownJob,
    /// 合规矩，但没有这个文件（或解析后跑出了输出目录）。
    NotFound(PathBuf),
}

/// 任务 `job_id` 的输出目录（`dirs` 里记的）里的一个文件，深度恢复与复制共用。`relative` 以 `/` 分隔，每一级都是普通名字
/// （[`is_plain_name`]），`flat` 时只能有一级；文件名不能以写入中途的后缀（[`PARTIAL_SUFFIX`]）结尾。
/// 解析（含联接与符号链接）后必须仍在 `dir` 之内（`flat` 时直接在 `dir` 里），且是文件。
fn file_in_output(
    dirs: &Mutex<HashMap<String, PathBuf>>,
    job_id: &str,
    relative: &str,
    flat: bool,
) -> Result<PathBuf, OutputLookup> {
    let parts: Vec<&str> = relative.split('/').collect();
    let valid = parts.iter().all(|part| is_plain_name(part))
        && (!flat || parts.len() == 1)
        && !relative.ends_with(PARTIAL_SUFFIX);
    if !valid {
        return Err(OutputLookup::Invalid);
    }
    let dir = lock(dirs)
        .get(job_id)
        .cloned()
        .ok_or(OutputLookup::UnknownJob)?;
    let full = parts.iter().fold(dir.clone(), |path, part| path.join(part));
    let (Ok(real_dir), Ok(real_file)) = (dir.canonicalize(), full.canonicalize()) else {
        return Err(OutputLookup::NotFound(full));
    };
    let inside = if flat {
        real_file.parent() == Some(real_dir.as_path())
    } else {
        real_file.starts_with(&real_dir) && real_file != real_dir
    };
    if inside && real_file.is_file() {
        Ok(full)
    } else {
        Err(OutputLookup::NotFound(full))
    }
}

/// 为打开、复制而保存的副本放在 [`data_dir`] 下的 `open-cache` 里，每次一个以任务 ID 命名的子目录。
pub(crate) fn open_cache_root() -> Result<PathBuf, HostError> {
    data_dir()
        .map(|dir| dir.join("open-cache"))
        .map_err(|error| HostError::new("outputUnavailable", error.to_string()))
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_use_the_interface_wire_format() {
        let image: Target =
            serde_json::from_value(json!({"kind": "image", "path": "a.img"})).unwrap();
        assert!(matches!(image, Target::Image { path } if path == "a.img"));
        let disk: Target =
            serde_json::from_value(json!({"kind": "disk", "diskNumber": 3})).unwrap();
        assert!(matches!(disk, Target::Disk { disk_number: 3 }));
        let volume: Target =
            serde_json::from_value(json!({"kind": "volume", "letter": "D"})).unwrap();
        assert!(matches!(&volume, Target::Volume { letter } if letter == "D"));
        assert!(volume.validate().is_ok());
        // 盘符要是一个字母：别的东西不交给代理
        for bad in ["", "DE", "1", ":", "\\"] {
            let target = Target::Volume {
                letter: bad.to_owned(),
            };
            assert_eq!(target.validate().unwrap_err().code, "invalidDisk", "{bad}");
        }
    }

    #[test]
    fn engine_errors_map_to_interface_codes() {
        assert_eq!(
            engine_error_code(error_code::OUTPUT_ON_SOURCE),
            "outputOnSource"
        );
        assert_eq!(
            engine_error_code(error_code::OUTPUT_UNAVAILABLE),
            "outputUnavailable"
        );
        assert_eq!(
            engine_error_code(error_code::SOURCE_UNAVAILABLE),
            "sourceUnavailable"
        );
        assert_eq!(engine_error_code(error_code::IMAGE_EXISTS), "imageExists");
        assert_eq!(
            engine_error_code(error_code::IMAGE_MISMATCH),
            "imageMismatch"
        );
        assert_eq!(engine_error_code(-32602), "engineRejected");
    }

    #[test]
    fn disk_numbers_are_bounded() {
        assert_eq!(disk_path(7).unwrap(), r"\\.\PhysicalDrive7");
        assert_eq!(disk_path(1000).unwrap_err().code, "invalidDisk");
    }

    #[test]
    fn only_plain_names_are_accepted() {
        for good in [
            "f0000012345.jpg",
            "f0000012345 (1).jpg",
            "照片 2026.jpg",
            "noext",
            "..hidden",
        ] {
            assert!(is_plain_name(good), "{good}");
        }
        for bad in [
            "",
            ".",
            "..",
            "../f0000012345.jpg",
            "a/b.jpg",
            "a\\b.jpg",
            "C:x.jpg",
            "f0000012345.jpg:stream",
            "nul\0.jpg",
        ] {
            assert!(!is_plain_name(bad), "{bad}");
        }
    }

    #[test]
    fn unknown_jobs_and_bad_names_do_not_reach_the_disk() {
        let engines = Engines::default();
        let error = engines.recovered_file("job", "../secret.txt").unwrap_err();
        assert_eq!(error.code, "invalidRecoveredName");
        let error = engines
            .recovered_file("job", "f0000012345.jpg")
            .unwrap_err();
        assert_eq!(error.code, "recoveredNotFound");
    }

    #[test]
    fn copied_paths_stay_inside_the_output_directory() {
        let dir = std::env::temp_dir().join("yisi-host-copied-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Photos")).unwrap();
        std::fs::write(dir.join("Photos").join("a.jpg"), b"x").unwrap();
        let engines = Engines::default();
        lock(&engines.copied_dirs).insert("job".to_owned(), dir.clone());
        assert_eq!(
            engines.copied_file("job", "Photos/a.jpg").unwrap(),
            dir.join("Photos").join("a.jpg")
        );
        // 写入中途的文件与备用数据流同样不接受，与深度恢复的规则相同
        std::fs::write(dir.join("Photos").join("b.jpg.part"), b"x").unwrap();
        for bad in [
            "",
            "../x",
            "Photos/../../x",
            "/etc/passwd",
            "C:/Windows/notepad.exe",
            "Photos/b.jpg.part",
            "Photos/a.jpg:stream",
            "Photos//a.jpg",
        ] {
            assert_eq!(
                engines.copied_file("job", bad).unwrap_err().code,
                "invalidCopiedPath",
                "{bad}"
            );
        }
        assert_eq!(
            engines.copied_file("job", "Photos").unwrap_err().code,
            "copiedNotFound"
        );
        assert_eq!(
            engines
                .copied_file("other", "Photos/a.jpg")
                .unwrap_err()
                .code,
            "copiedNotFound"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn executable_types_are_not_opened() {
        for name in ["setup.EXE", "run.bat", "a.lnk", "x.ps1", "y.hta", "z.Js"] {
            assert!(is_executable_type(Path::new(name)), "{name}");
        }
        for name in ["photo.jpg", "doc.pdf", "noext", "archive.zip", "page.html"] {
            assert!(!is_executable_type(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn job_ids_are_restricted() {
        assert!(validate_job_id("2f1c9a3e-6b4d-4c55-9f0e-1a2b3c4d5e6f").is_ok());
        for bad in ["", "a b", "../x", "任务", &"x".repeat(65)] {
            assert!(validate_job_id(bad).is_err(), "{bad}");
        }
    }
}
