use std::ffi::CStr;
use std::fs::File;
use std::io::{Cursor, IoSlice, IoSliceMut, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::Sender;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, ImageReader, RgbaImage};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::net::{
    AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketFlags, SocketType, recvmsg, send,
    sendmsg, socketpair,
};
use serde::{Deserialize, Serialize};

use crate::archive::{self, ArchiveFormat, Member};
use crate::process::{self, Limits};
use crate::safe_fs;
use crate::thumbnails;

pub const FLAG: &str = "--preview-worker";
pub const POOL_FLAG: &str = "--preview-worker-pool";
pub const MAX_IDLE_WORKERS: usize = 4;
pub const MAX_JOBS_PER_WORKER: usize = 64;
pub const IMAGE_TIMEOUT: Duration = Duration::from_secs(30);
pub const SIZE_TIMEOUT: Duration = Duration::from_secs(10);
pub const LIST_TIMEOUT: Duration = Duration::from_secs(40);
pub const CPU_SECONDS: u64 = 30;
pub const DATA_BYTES: u64 = 2 << 30;
pub const OPEN_FILES: u64 = 32;
pub const LIST_OUTPUT_BYTES: usize = 64 << 20;
pub const ANIMATION_TIMEOUT: Duration = Duration::from_secs(60);
pub const ANIMATION_MAX_BYTES: usize = 128 << 20;
pub const ANIMATION_MAX_FRAMES: usize = 1000;
const HEADER_BYTES: usize = 8;
const SIZE_HEADER_BYTES: usize = 64 * 1024;
const SIZE_FALLBACK_BYTES: usize = 1 << 20;
const REQUEST_HEADER_BYTES: usize = 4;
const REQUEST_MAX_BYTES: usize = 4096;
const RESPONSE_HEADER_BYTES: usize = 8;
const ERROR_BYTES: usize = 4096;
const POOL_OK: u32 = 0;
const POOL_FAILED: u32 = 1;
const SPAWN_THREAD: &str = "preview-worker-spawn";
const ERROR_CHARS: usize = 160;
const STOPPED: &str = "The preview helper stopped while reading this file";

const HEADER_SCAN: usize = 64;
const AVIF_BRANDS: &[&[u8]] = &[b"avif", b"avis"];
const HEIF_BRANDS: &[&[u8]] = &[
    b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx", b"mif1", b"msf1",
];
const DAV1D_LIBRARY: &CStr = c"libdav1d.so.7";
const HEIF_LIBRARY: &CStr = c"libheif.so.1";
const HEIF_INIT: &CStr = c"heif_init";
const TGA_HEADER_BYTES: usize = 18;
const SYS_CREATE_RULESET: libc::c_long = 444;
const SYS_RESTRICT_SELF: libc::c_long = 446;
const CREATE_RULESET_VERSION: u32 = 1;
const FS_ACCESS_BITS: [(i64, u32); 4] = [(1, 13), (2, 14), (3, 15), (5, 16)];
const NET_ACCESS_ALL: u64 = 0b11;
const SCOPE_ALL: u64 = 0b11;
const NET_ABI: i64 = 4;
const SCOPE_ABI: i64 = 6;

pub type Decoder = fn(&[u8], u32, bool) -> Result<Rgba>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rgba {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub delays_ms: Vec<u32>,
}

impl Rgba {
    pub fn new(width: u32, height: u32, pixels: Vec<u8>, max_px: u32) -> Result<Rgba> {
        Rgba::animated(width, height, pixels, Vec::new(), max_px)
    }

    pub fn animated(
        width: u32,
        height: u32,
        pixels: Vec<u8>,
        delays_ms: Vec<u32>,
        max_px: u32,
    ) -> Result<Rgba> {
        let fits = (1..=max_px).contains(&width) && (1..=max_px).contains(&height);
        let frames = delays_ms.len().max(1) as u64;
        let total = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|px| px.checked_mul(4))
            .and_then(|frame| frame.checked_mul(frames));
        let within = delays_ms.len() <= ANIMATION_MAX_FRAMES
            && total.is_some_and(|total| {
                (frames == 1 || total <= ANIMATION_MAX_BYTES as u64) && pixels.len() as u64 == total
            });
        if !fits || !within {
            bail!("the decoded image has the wrong size");
        }
        Ok(Rgba {
            width,
            height,
            pixels,
            delays_ms,
        })
    }

    pub fn frame_count(&self) -> usize {
        self.delays_ms.len().max(1)
    }

    pub fn frame_bytes(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }

    pub fn frame(&self, index: usize) -> &[u8] {
        let size = self.frame_bytes();
        &self.pixels[index * size..(index + 1) * size]
    }

    pub fn into_first_frame(mut self) -> Rgba {
        self.pixels.truncate(self.frame_bytes());
        self.delays_ms.clear();
        self
    }

    fn encode(self) -> Vec<u8> {
        let mut out =
            Vec::with_capacity(HEADER_BYTES + 4 + 4 * self.delays_ms.len() + self.pixels.len());
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&(self.delays_ms.len() as u32).to_le_bytes());
        for delay in &self.delays_ms {
            out.extend_from_slice(&delay.to_le_bytes());
        }
        out.extend_from_slice(&self.pixels);
        out
    }

    fn decode(mut bytes: Vec<u8>, max_px: u32) -> Result<Rgba> {
        let word = |bytes: &[u8], at: usize| -> Result<u32> {
            let slice = bytes
                .get(at..at + 4)
                .context("the decoded image has the wrong size")?;
            Ok(u32::from_le_bytes(slice.try_into()?))
        };
        let width = word(&bytes, 0)?;
        let height = word(&bytes, 4)?;
        let count = word(&bytes, 8)? as usize;
        if count > ANIMATION_MAX_FRAMES {
            bail!("the decoded image has the wrong size");
        }
        let delays_ms = (0..count)
            .map(|i| word(&bytes, 12 + 4 * i))
            .collect::<Result<Vec<u32>>>()?;
        let header = 12 + 4 * count;
        let frames = count.max(1) as u64;
        let expected = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|px| px.checked_mul(4))
            .and_then(|frame| frame.checked_mul(frames));
        let payload = bytes
            .len()
            .checked_sub(header)
            .context("the decoded image has the wrong size")?;
        if expected != Some(payload as u64) {
            bail!("the decoded image has the wrong size");
        }
        bytes.drain(..header);
        Rgba::animated(width, height, bytes, delays_ms, max_px)
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum Job {
    Image(u32),
    Animation(u32),
    Size,
    List(ArchiveFormat),
}

impl Job {
    fn timeout(self) -> Duration {
        match self {
            Job::Image(_) => IMAGE_TIMEOUT,
            Job::Animation(_) => ANIMATION_TIMEOUT,
            Job::Size => SIZE_TIMEOUT,
            Job::List(_) => LIST_TIMEOUT,
        }
    }

    fn max_output(self) -> usize {
        let header = 12 + 4 * ANIMATION_MAX_FRAMES;
        match self {
            Job::Image(px) => header + (px as usize).pow(2) * 4,
            Job::Animation(px) => header + ((px as usize).pow(2) * 4).max(ANIMATION_MAX_BYTES),
            Job::Size => HEADER_BYTES,
            Job::List(_) => LIST_OUTPUT_BYTES,
        }
    }

    fn perform(self, input: File, decode: Decoder) -> Result<Vec<u8>> {
        match self {
            Job::Image(px) => Ok(decode(&read_capped(input)?, px, false)?
                .into_first_frame()
                .encode()),
            Job::Animation(px) => Ok(decode(&read_capped(input)?, px, true)?.encode()),
            Job::Size => {
                let (w, h) = read_header_size(input)?;
                Ok([w.to_le_bytes(), h.to_le_bytes()].concat())
            }
            Job::List(format) => Ok(serde_json::to_vec(&archive::read_members(input, format)?)?),
        }
    }
}

static PROGRAM: OnceLock<PathBuf> = OnceLock::new();

pub fn enable(program: impl Into<PathBuf>) {
    let _ = PROGRAM.set(program.into());
}

pub(crate) fn program() -> Option<&'static Path> {
    PROGRAM.get().map(PathBuf::as_path)
}

pub fn limits() -> Limits {
    Limits {
        cpu_seconds: Some(CPU_SECONDS),
        data_bytes: Some(DATA_BYTES),
        file_bytes: Some(0),
        open_files: OPEN_FILES,
        nice: process::NICE,
    }
}

fn run<T>(job: Job, path: &Path, parse: impl FnOnce(Vec<u8>) -> Result<T>) -> Result<T> {
    let input = safe_fs::open_regular(path)?;
    match PROGRAM.get() {
        Some(program) if landlock_available() => {
            pool().run(program, job, input, job.timeout(), parse)
        }
        Some(program) => parse(run_program(program, job, input)?),
        None => parse(job.perform(input, decode_builtin)?),
    }
}

fn run_program(program: &Path, job: Job, input: File) -> Result<Vec<u8>> {
    let mut command = Command::new(program);
    command.arg(FLAG).arg(serde_json::to_string(&job)?);
    let output = process::run_with_input(
        &mut command,
        &limits(),
        job.timeout(),
        job.max_output(),
        Stdio::from(input),
    )
    .map_err(|e| anyhow::anyhow!("{STOPPED}: {e}"))?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    if output.status.code().is_none() {
        bail!(STOPPED);
    }
    let message: String = String::from_utf8_lossy(&output.stderr)
        .chars()
        .filter(|c| !c.is_control())
        .take(ERROR_CHARS)
        .collect();
    if message.is_empty() {
        bail!(STOPPED);
    }
    bail!(message)
}

struct Worker {
    child: Child,
    socket: File,
    jobs: usize,
    codecs: Codecs,
}

struct SpawnRequest {
    program: PathBuf,
    codecs: Codecs,
    reply: Sender<Result<Worker>>,
}

struct Spawner {
    requests: Sender<SpawnRequest>,
}

impl Spawner {
    fn new() -> Self {
        let (requests, receiver) = crossbeam_channel::unbounded::<SpawnRequest>();
        let _ = std::thread::Builder::new()
            .name(SPAWN_THREAD.into())
            .spawn(move || {
                for request in receiver {
                    let worker = spawn_worker(&request.program, request.codecs);
                    let _ = request.reply.send(worker);
                }
            });
        Self { requests }
    }

    fn spawn(&self, program: &Path, codecs: Codecs) -> Result<Worker> {
        let (reply, response) = crossbeam_channel::bounded(1);
        self.requests
            .send(SpawnRequest {
                program: program.to_path_buf(),
                codecs,
                reply,
            })
            .map_err(|_| anyhow!("the preview spawner stopped"))?;
        response
            .recv()
            .map_err(|_| anyhow!("the preview spawner stopped"))?
    }
}

struct WorkerPool {
    idle: Mutex<Vec<Worker>>,
    spawner: Spawner,
}

impl WorkerPool {
    fn new() -> Self {
        Self {
            idle: Mutex::new(Vec::new()),
            spawner: Spawner::new(),
        }
    }

    fn run<T>(
        &self,
        program: &Path,
        job: Job,
        input: File,
        timeout: Duration,
        parse: impl FnOnce(Vec<u8>) -> Result<T>,
    ) -> Result<T> {
        let codecs = input_codecs(&input);
        let mut worker = self
            .checkout(program, codecs)
            .map_err(|e| anyhow!("{STOPPED}: {e}"))?;
        let result = parse(worker.perform(job, &input, timeout)?)?;
        worker.jobs += 1;
        if worker.jobs < MAX_JOBS_PER_WORKER {
            let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            if idle.len() < MAX_IDLE_WORKERS {
                idle.push(worker);
            }
        }
        Ok(result)
    }

    fn checkout(&self, program: &Path, codecs: Codecs) -> Result<Worker> {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        idle.retain_mut(|worker| matches!(worker.child.try_wait(), Ok(None)));
        if let Some(index) = idle.iter().position(|worker| worker.codecs == codecs) {
            return Ok(idle.swap_remove(index));
        }
        drop(idle);
        self.spawner.spawn(program, codecs)
    }
}

static POOL: OnceLock<WorkerPool> = OnceLock::new();

fn pool() -> &'static WorkerPool {
    POOL.get_or_init(WorkerPool::new)
}

impl Worker {
    fn perform(&mut self, job: Job, input: &File, timeout: Duration) -> Result<Vec<u8>> {
        send_request(&self.socket, job, input).map_err(|_| anyhow::anyhow!(STOPPED))?;
        let deadline = Instant::now() + timeout;
        read_response(&self.socket, deadline, job.max_output())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            process::kill_group(&mut self.child);
            let _ = self.child.wait();
        }
    }
}

fn spawn_worker(program: &Path, codecs: Codecs) -> Result<Worker> {
    let (parent, inherited) = socketpair(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )?;
    let mut command = Command::new(program);
    process::harden(&mut command, &limits());
    command
        .arg(POOL_FLAG)
        .arg(codecs.arg())
        .stdin(Stdio::from(inherited))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = command
        .spawn()
        .context("the preview helper could not start")?;
    Ok(Worker {
        child,
        socket: File::from(parent),
        jobs: 0,
        codecs,
    })
}

fn send_request(socket: &File, job: Job, input: &File) -> std::io::Result<()> {
    let payload = serde_json::to_vec(&job).map_err(std::io::Error::other)?;
    let len = u32::try_from(payload.len()).map_err(std::io::Error::other)?;
    let mut frame = Vec::with_capacity(REQUEST_HEADER_BYTES + payload.len());
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(&payload);
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let fd = input.as_fd();
    let fds = [fd];
    if !control.push(SendAncillaryMessage::ScmRights(&fds)) {
        return Err(std::io::Error::other("the input could not be passed"));
    }
    let iov = [IoSlice::new(&frame)];
    let sent = loop {
        match sendmsg(
            socket,
            &iov,
            &mut control,
            SendFlags::NOSIGNAL | SendFlags::DONTWAIT,
        ) {
            Ok(sent) => break sent,
            Err(Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        }
    };
    if sent != frame.len() {
        return Err(std::io::Error::other("the request was incomplete"));
    }
    Ok(())
}

fn write_socket(socket: &File, mut bytes: &[u8]) -> std::io::Result<()> {
    while !bytes.is_empty() {
        match send(socket, bytes, SendFlags::NOSIGNAL) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "the connection closed",
                ));
            }
            Ok(sent) => bytes = &bytes[sent..],
            Err(Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn write_response(socket: &File, status: u32, payload: &[u8]) -> std::io::Result<()> {
    let len = u32::try_from(payload.len()).map_err(std::io::Error::other)?;
    let mut header = [0u8; RESPONSE_HEADER_BYTES];
    header[..4].copy_from_slice(&status.to_le_bytes());
    header[4..].copy_from_slice(&len.to_le_bytes());
    write_socket(socket, &header)?;
    write_socket(socket, payload)
}

fn read_response(socket: &File, deadline: Instant, max_output: usize) -> Result<Vec<u8>> {
    let mut header = [0u8; RESPONSE_HEADER_BYTES];
    read_exact_deadline(socket, &mut header, deadline)?;
    let status = u32::from_le_bytes(header[..4].try_into()?);
    let len = u32::from_le_bytes(header[4..].try_into()?) as usize;
    if status != POOL_OK && status != POOL_FAILED {
        bail!(STOPPED);
    }
    let limit = if status == POOL_OK {
        max_output
    } else {
        ERROR_BYTES
    };
    if len > limit {
        bail!("{STOPPED}: the tool produced too much output");
    }
    let mut payload = vec![0u8; len];
    read_exact_deadline(socket, &mut payload, deadline)?;
    if status == POOL_OK {
        return Ok(payload);
    }
    let message: String = String::from_utf8_lossy(&payload)
        .chars()
        .filter(|c| !c.is_control())
        .take(ERROR_CHARS)
        .collect();
    if message.is_empty() {
        bail!(STOPPED);
    }
    bail!(message)
}

fn read_exact_deadline(socket: &File, bytes: &mut [u8], deadline: Instant) -> Result<()> {
    let mut offset = 0;
    let mut reader = socket;
    while offset < bytes.len() {
        let now = Instant::now();
        if now >= deadline {
            bail!("{STOPPED}: the tool took too long");
        }
        let wait = deadline.duration_since(now);
        let mut fds = [PollFd::from_borrowed_fd(socket.as_fd(), PollFlags::IN)];
        let timeout = Timespec::try_from(wait)?;
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => bail!("{STOPPED}: the tool took too long"),
            Ok(_) => {
                let events = fds[0].revents();
                if events.is_empty() {
                    continue;
                }
                if events.contains(PollFlags::NVAL) {
                    bail!(STOPPED);
                }
                match reader.read(&mut bytes[offset..]) {
                    Ok(0) => bail!(STOPPED),
                    Ok(read) => offset += read,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => bail!(STOPPED),
                }
            }
            Err(Errno::INTR) => continue,
            Err(_) => bail!(STOPPED),
        }
    }
    Ok(())
}

fn read_request(mut socket: &File) -> Result<Option<(Job, File)>> {
    let mut header = [0u8; REQUEST_HEADER_BYTES];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let mut iov = [IoSliceMut::new(&mut header)];
    let first = loop {
        match recvmsg(socket, &mut iov, &mut control, RecvFlags::CMSG_CLOEXEC) {
            Ok(result) => break result,
            Err(Errno::INTR) => continue,
            Err(error) => return Err(error.into()),
        }
    };
    if first.flags.contains(ReturnFlags::CTRUNC) {
        bail!("the request had too many inputs");
    }
    if first.bytes == 0 {
        return Ok(None);
    }
    let mut input = None;
    for message in control.drain() {
        if let RecvAncillaryMessage::ScmRights(fds) = message {
            for fd in fds {
                if input.replace(fd).is_some() {
                    bail!("the request had too many inputs");
                }
            }
        }
    }
    let input = input.context("the request had no input")?;
    socket.read_exact(&mut header[first.bytes..])?;
    let size = u32::from_le_bytes(header) as usize;
    if size > REQUEST_MAX_BYTES - REQUEST_HEADER_BYTES {
        bail!("the request was too large");
    }
    let mut payload = vec![0u8; size];
    socket.read_exact(&mut payload)?;
    let job: Job = serde_json::from_slice(&payload)?;
    Ok(Some((job, File::from(input))))
}

pub fn decode_image(path: &Path, max_px: u32) -> Result<Rgba> {
    run(Job::Image(max_px), path, |bytes| {
        Rgba::decode(bytes, max_px)
    })
}

pub fn decode_animation(path: &Path, max_px: u32) -> Result<Rgba> {
    run(Job::Animation(max_px), path, |bytes| {
        Rgba::decode(bytes, max_px)
    })
}

pub fn image_size(path: &Path) -> Result<(u32, u32)> {
    run(Job::Size, path, parse_size)
}

fn parse_size(bytes: Vec<u8>) -> Result<(u32, u32)> {
    let size = <[u8; HEADER_BYTES]>::try_from(bytes.as_slice()).context("reading the size")?;
    let width = u32::from_le_bytes(size[0..4].try_into()?);
    let height = u32::from_le_bytes(size[4..8].try_into()?);
    Ok((width, height))
}

pub fn archive_members(path: &Path, format: ArchiveFormat) -> Result<Vec<Member>> {
    run(Job::List(format), path, |bytes| {
        let members: Vec<Member> = serde_json::from_slice(&bytes).context("reading the listing")?;
        if members.len() as u64 > archive::MAX_ENTRIES {
            bail!("the archive has too many files to list");
        }
        Ok(members)
    })
}

fn read_capped(input: File) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    input
        .take(thumbnails::IMAGE_MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > thumbnails::IMAGE_MAX_BYTES {
        bail!("the image is too large to preview");
    }
    Ok(bytes)
}

fn looks_like_tga(bytes: &[u8]) -> bool {
    bytes.len() > TGA_HEADER_BYTES
        && bytes[1] <= 1
        && matches!(bytes[2], 1..=3 | 9..=11)
        && matches!(bytes[16], 8 | 15 | 16 | 24 | 32)
        && bytes[12..14] != [0, 0]
        && bytes[14..16] != [0, 0]
}

fn reader(bytes: &[u8]) -> Result<ImageReader<Cursor<&[u8]>>> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    if reader.format().is_none() && looks_like_tga(bytes) {
        reader.set_format(ImageFormat::Tga);
    }
    reader.limits(thumbnails::image_limits());
    Ok(reader)
}

fn header_size(bytes: &[u8]) -> Result<(u32, u32)> {
    reader(bytes)?
        .into_dimensions()
        .context("reading the image header")
}

fn read_header_size(mut input: File) -> Result<(u32, u32)> {
    let mut bytes = Vec::with_capacity(SIZE_HEADER_BYTES);
    (&mut input)
        .take(SIZE_HEADER_BYTES as u64)
        .read_to_end(&mut bytes)?;
    let reader = reader(&bytes)?;
    let format = reader.format();
    let mut err = match reader.into_dimensions() {
        Ok(size) => return Ok(size),
        Err(error) => anyhow::Error::from(error),
    };
    if bytes.len() < SIZE_HEADER_BYTES
        || !matches!(format, Some(ImageFormat::Jpeg | ImageFormat::Tiff))
    {
        return Err(err).context("reading the image header");
    }
    for limit in [SIZE_FALLBACK_BYTES as u64, thumbnails::IMAGE_MAX_BYTES + 1] {
        let extra = limit.saturating_sub(bytes.len() as u64);
        if extra == 0 {
            continue;
        }
        let prev = bytes.len();
        (&mut input).take(extra).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > thumbnails::IMAGE_MAX_BYTES {
            bail!("the image is too large to preview");
        }
        if bytes.len() == prev {
            break;
        }
        match header_size(&bytes) {
            Ok(size) => return Ok(size),
            Err(next) => err = next,
        }
        if (bytes.len() as u64) < limit {
            break;
        }
    }
    Err(err).context("reading the image header")
}

fn srgb(linear: f32) -> f32 {
    if linear <= 0.003_130_8 {
        linear * 12.92
    } else {
        1.055 * linear.powf(1.0 / 2.4) - 0.055
    }
}

fn is_linear(image: &DynamicImage) -> bool {
    matches!(
        image,
        DynamicImage::ImageRgb32F(_) | DynamicImage::ImageRgba32F(_)
    )
}

fn displayable(image: DynamicImage) -> RgbaImage {
    if !is_linear(&image) {
        return image.into_rgba8();
    }
    let mut linear = image.into_rgba32f();
    for pixel in linear.pixels_mut() {
        for channel in &mut pixel.0[..3] {
            *channel = srgb(channel.clamp(0.0, 1.0));
        }
    }
    DynamicImage::ImageRgba32F(linear).into_rgba8()
}

pub fn decode_builtin(bytes: &[u8], max_px: u32, _animate: bool) -> Result<Rgba> {
    let (width, height) = header_size(bytes)?;
    if u64::from(width) * u64::from(height) > thumbnails::IMAGE_MAX_PIXELS {
        bail!("the image is too large to preview");
    }
    let image = reader(bytes)?.decode().context("decoding the image")?;
    let image = if image.width().max(image.height()) <= max_px {
        image
    } else if is_linear(&image) {
        image.resize(max_px, max_px, FilterType::Triangle)
    } else {
        image.thumbnail(max_px, max_px)
    };
    let rgba = displayable(image);
    Rgba::new(rgba.width(), rgba.height(), rgba.into_raw(), max_px)
}

fn load_library(name: &CStr) -> Option<*mut libc::c_void> {
    #[cfg_attr(not(test), expect(unsafe_code))]
    let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
    (!handle.is_null()).then_some(handle)
}

#[cfg_attr(not(test), expect(unsafe_code))]
fn load_heif() {
    let Some(library) = load_library(HEIF_LIBRARY) else {
        return;
    };
    let symbol = unsafe { libc::dlsym(library, HEIF_INIT.as_ptr()) };
    if !symbol.is_null() {
        let init: unsafe extern "C" fn(*mut libc::c_void) -> HeifError =
            unsafe { std::mem::transmute(symbol) };
        unsafe { init(std::ptr::null_mut()) };
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Codecs {
    #[default]
    None,
    Avif,
    Heif,
}

impl Codecs {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "none" => Some(Self::None),
            "avif" => Some(Self::Avif),
            "heif" => Some(Self::Heif),
            _ => None,
        }
    }

    fn arg(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Avif => "avif",
            Self::Heif => "heif",
        }
    }
}

fn classify_codecs(head: &[u8]) -> Codecs {
    if head.get(4..8) != Some(b"ftyp") {
        return Codecs::None;
    }
    let brands = |known: &[&[u8]]| head[8..].chunks(4).any(|brand| known.contains(&brand));
    if brands(AVIF_BRANDS) {
        Codecs::Avif
    } else if brands(HEIF_BRANDS) {
        Codecs::Heif
    } else {
        Codecs::None
    }
}

fn load_codecs_profile(codecs: Codecs) {
    match codecs {
        Codecs::None => {}
        Codecs::Avif => {
            if load_library(DAV1D_LIBRARY).is_none() {
                load_heif();
            }
        }
        Codecs::Heif => load_heif(),
    }
}

fn load_codecs(input: &File) {
    load_codecs_profile(input_codecs(input));
}

fn input_codecs(input: &File) -> Codecs {
    let mut head = [0; HEADER_SCAN];
    let read = input.read_at(&mut head, 0).unwrap_or(0);
    classify_codecs(&head[..read])
}

#[repr(C)]
struct HeifError {
    code: libc::c_int,
    subcode: libc::c_int,
    message: *const libc::c_char,
}

#[repr(C)]
struct RulesetAttr {
    fs: u64,
    net: u64,
    scoped: u64,
}

#[cfg_attr(not(test), expect(unsafe_code))]
fn landlock_abi() -> libc::c_long {
    unsafe {
        libc::syscall(
            SYS_CREATE_RULESET,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            CREATE_RULESET_VERSION,
        )
    }
}

pub fn landlock_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| landlock_abi() >= 1)
}

#[cfg_attr(not(test), expect(unsafe_code))]
pub fn lockdown() -> Result<bool> {
    rustix::thread::set_no_new_privs(true)?;
    let abi = landlock_abi();
    if abi < 1 {
        return Ok(false);
    }
    let bits = FS_ACCESS_BITS
        .iter()
        .rev()
        .find(|(since, _)| abi >= *since)
        .map_or(13, |(_, bits)| *bits);
    let attr = RulesetAttr {
        fs: (1u64 << bits) - 1,
        net: if abi >= NET_ABI { NET_ACCESS_ALL } else { 0 },
        scoped: if abi >= SCOPE_ABI { SCOPE_ALL } else { 0 },
    };
    let size = if abi >= SCOPE_ABI {
        size_of_val(&attr)
    } else if abi >= NET_ABI {
        2 * size_of::<u64>()
    } else {
        size_of::<u64>()
    };
    let fd = unsafe { libc::syscall(SYS_CREATE_RULESET, &attr, size, 0u32) };
    if fd < 0 {
        bail!(std::io::Error::last_os_error());
    }
    let ruleset = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    if unsafe { libc::syscall(SYS_RESTRICT_SELF, ruleset.as_raw_fd(), 0u32) } != 0 {
        bail!(std::io::Error::last_os_error());
    }
    Ok(true)
}

pub fn serve(args: &[String], decode: Decoder) -> i32 {
    let outcome = (|| -> Result<Vec<u8>> {
        let job: Job = serde_json::from_str(args.first().context("no job was given")?)?;
        let input = File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
        load_codecs(&input);
        lockdown()?;
        job.perform(input, decode)
    })();
    match outcome {
        Ok(bytes) => {
            let mut out = std::io::stdout().lock();
            if out.write_all(&bytes).and_then(|()| out.flush()).is_err() {
                return 1;
            }
            0
        }
        Err(e) => {
            eprint!("{e:#}");
            1
        }
    }
}

pub fn serve_pool(args: &[String], decode: Decoder) -> i32 {
    let outcome = (|| -> Result<()> {
        let codecs = args
            .first()
            .and_then(|arg| Codecs::parse(arg))
            .context("the worker codecs were invalid")?;
        let socket = File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
        load_codecs_profile(codecs);
        if !lockdown()? {
            bail!("Landlock is unavailable");
        }
        serve_jobs(&socket, decode)
    })();
    match outcome {
        Ok(()) => 0,
        Err(error) => {
            eprint!("{error:#}");
            1
        }
    }
}

fn serve_jobs(socket: &File, decode: Decoder) -> Result<()> {
    let mut jobs = 0;
    loop {
        let Some((job, input)) = read_request(socket)? else {
            return Ok(());
        };
        jobs += 1;
        match job.perform(input, decode) {
            Ok(bytes) => {
                write_response(socket, POOL_OK, &bytes)?;
                if jobs >= MAX_JOBS_PER_WORKER {
                    return Ok(());
                }
            }
            Err(error) => {
                let message: String = format!("{error:#}")
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(ERROR_CHARS)
                    .collect();
                let _ = write_response(socket, POOL_FAILED, message.as_bytes());
                return Err(error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scripts::write_exec;
    use std::os::unix::process::CommandExt;

    fn png(dir: &Path, width: u32, height: u32) -> PathBuf {
        let path = dir.join("picture.png");
        image::RgbaImage::new(width, height).save(&path).unwrap();
        path
    }

    #[test]
    fn a_locked_down_process_cannot_open_files_or_run_programs() {
        let mut command = Command::new("/bin/true");
        unsafe {
            command.pre_exec(move || {
                if !lockdown().map_err(std::io::Error::other)? {
                    return Err(std::io::Error::from_raw_os_error(libc::ENOSYS));
                }
                let fd = libc::open(c"/etc/passwd".as_ptr(), libc::O_RDONLY);
                if fd >= 0 {
                    return Err(std::io::Error::from_raw_os_error(libc::EEXIST));
                }
                Ok(())
            });
        }
        let error = command.spawn().map(|mut child| child.wait()).unwrap_err();
        match error.raw_os_error() {
            Some(libc::ENOSYS) => eprintln!("landlock is not available here"),
            Some(code) => assert_eq!(code, libc::EACCES, "{error}"),
            None => panic!("{error}"),
        }
    }

    #[test]
    fn decoded_pixels_are_checked_against_their_size() {
        assert!(Rgba::new(2, 2, vec![0; 16], 4).is_ok());
        assert!(Rgba::new(2, 2, vec![0; 15], 4).is_err());
        assert!(Rgba::new(8, 1, vec![0; 32], 4).is_err());
        assert!(Rgba::decode(vec![255; 12], 4).is_err());
        assert!(Rgba::animated(2, 2, vec![0; 32], vec![40, 40], 4).is_ok());
        assert!(Rgba::animated(2, 2, vec![0; 16], vec![40, 40], 4).is_err());
        let moving = Rgba::animated(1, 1, vec![1, 1, 1, 1, 2, 2, 2, 2], vec![30, 50], 4).unwrap();
        assert_eq!(moving.frame(1), &[2, 2, 2, 2]);
        assert_eq!(Rgba::decode(moving.clone().encode(), 4).unwrap(), moving);
        let mut lying = Rgba::new(1, 1, vec![0; 4], 4).unwrap().encode();
        lying[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(Rgba::decode(lying, 4).is_err());
        assert!(Rgba::animated(u32::MAX, u32::MAX, Vec::new(), Vec::new(), 0).is_err());
        assert!(Rgba::animated(u32::MAX, u32::MAX, Vec::new(), Vec::new(), u32::MAX).is_err());
    }

    #[test]
    fn images_shrink_to_the_requested_side() {
        let dir = tempfile::tempdir().unwrap();
        let rgba = decode_image(&png(dir.path(), 300, 150), 100).unwrap();
        assert_eq!((rgba.width, rgba.height), (100, 50));
        assert_eq!(image_size(&png(dir.path(), 30, 20)).unwrap(), (30, 20));
    }

    #[test]
    fn header_size_reads_large_padded_png_without_loading_whole_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = png(dir.path(), 64, 48);
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(thumbnails::IMAGE_MAX_BYTES + 1024).unwrap();
        assert_eq!(image_size(&path).unwrap(), (64, 48));
    }

    #[test]
    fn header_size_reads_jpeg_past_initial_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("exif_heavy.jpg");
        let mut base = Vec::new();
        image::RgbImage::new(32, 24)
            .write_to(&mut Cursor::new(&mut base), ImageFormat::Jpeg)
            .unwrap();
        let mut padded = Vec::with_capacity(base.len() + 90_000);
        padded.extend_from_slice(&base[..2]);
        for _ in 0..2 {
            padded.extend_from_slice(&[0xff, 0xfe]);
            let len: u16 = 45_002;
            padded.extend_from_slice(&len.to_be_bytes());
            padded.resize(padded.len() + 45_000, b'x');
        }
        padded.extend_from_slice(&base[2..]);
        std::fs::write(&path, padded).unwrap();
        assert_eq!(image_size(&path).unwrap(), (32, 24));
    }

    #[test]
    fn header_size_rejects_bad_and_unreadable_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.png");
        std::fs::write(&empty, b"").unwrap();
        assert!(image_size(&empty).is_err());

        let truncated = dir.path().join("truncated.png");
        std::fs::write(&truncated, b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0").unwrap();
        assert!(image_size(&truncated).is_err());

        let corrupt_large = dir.path().join("corrupt.png");
        let mut bytes = b"\x89PNG\r\n\x1a\nbad".to_vec();
        bytes.resize(SIZE_HEADER_BYTES + 4096, 0);
        std::fs::write(&corrupt_large, bytes).unwrap();
        assert!(image_size(&corrupt_large).is_err());

        let giant = png(dir.path(), thumbnails::IMAGE_MAX_SIDE + 1, 1);
        assert!(image_size(&giant).is_err());

        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt;
            let locked = png(dir.path(), 8, 8);
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            let result = image_size(&locked);
            let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o600));
            assert!(result.is_err());
        }
    }

    #[test]
    fn a_helper_that_crashes_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let helper = dir.path().join("helper");
        write_exec(&helper, "#!/bin/sh\nkill -SEGV $$\n");
        let input = File::open(png(dir.path(), 4, 4)).unwrap();
        let error = run_program(&helper, Job::Image(64), input).unwrap_err();
        assert_eq!(error.to_string(), STOPPED);
    }

    #[test]
    fn a_helper_that_reports_a_failure_passes_it_on() {
        let dir = tempfile::tempdir().unwrap();
        let helper = dir.path().join("helper");
        write_exec(&helper, "#!/bin/sh\nprintf 'bad\\033[2Jfile' >&2\nexit 1\n");
        let input = File::open(png(dir.path(), 4, 4)).unwrap();
        let error = run_program(&helper, Job::Size, input).unwrap_err();
        assert_eq!(error.to_string(), "bad[2Jfile");
    }

    #[test]
    fn helpers_do_not_inherit_the_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        let helper = dir.path().join("helper");
        write_exec(&helper, "#!/bin/sh\npwd -P >&2\nexit 1\n");
        let input = File::open(png(dir.path(), 4, 4)).unwrap();
        let error = run_program(&helper, Job::Size, input).unwrap_err();
        assert_eq!(error.to_string(), "/");
    }

    fn fake_pool_helper(dir: &Path, script: &str) -> PathBuf {
        let helper = dir.join("helper");
        let marker = dir.join("first");
        let reply = "printf '\\000\\000\\000\\000\\010\\000\\000\\000\\002\\000\\000\\000\\002\\000\\000\\000' >&0";
        write_exec(
            &helper,
            &format!(
                "#!/bin/sh\nMARKER='{}'\n{}\n{}\nexec sleep 10\n",
                marker.display(),
                script,
                reply
            ),
        );
        helper
    }

    #[test]
    fn invalid_worker_replies_discard_the_process() {
        let dir = tempfile::tempdir().unwrap();
        let pool = WorkerPool::new();
        let image = png(dir.path(), 4, 4);
        for reply in [
            r"printf '\000\000\000\000\001\000\000\000x' >&0",
            r"printf '\000\000\000\000\011\000\000\000' >&0",
            r"printf '\002\000\000\000\000\000\000\000' >&0",
        ] {
            let helper = fake_pool_helper(dir.path(), reply);
            let input = File::open(&image).unwrap();
            assert!(
                pool.run(&helper, Job::Size, input, SIZE_TIMEOUT, parse_size)
                    .is_err()
            );
            assert!(pool.idle.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn codec_profiles_use_separate_workers_and_drop_reaps_them() {
        let dir = tempfile::tempdir().unwrap();
        let helper = fake_pool_helper(dir.path(), r#": > "$MARKER-$2""#);
        let pool = WorkerPool::new();
        let mut pids = Vec::new();
        for (brand, profile) in [("png ", "none"), ("avif", "avif"), ("heic", "heif")] {
            let path = dir.path().join(profile);
            std::fs::write(&path, format!("....ftyp{brand}")).unwrap();
            let input = File::open(path).unwrap();
            assert_eq!(
                pool.run(&helper, Job::Size, input, SIZE_TIMEOUT, parse_size)
                    .unwrap(),
                (2, 2)
            );
            let idle = pool.idle.lock().unwrap();
            let worker = idle.last().unwrap();
            let pid = worker.child.id();
            assert!(dir.path().join(format!("first-{profile}")).exists());
            pids.push(pid);
        }
        drop(pool);
        for pid in pids {
            assert!(!Path::new(&format!("/proc/{pid}")).exists());
        }
    }

    #[test]
    fn a_crashed_worker_is_replaced_for_the_next_job() {
        let dir = tempfile::tempdir().unwrap();
        let helper = fake_pool_helper(
            dir.path(),
            "if [ ! -e \"$MARKER\" ]; then : > \"$MARKER\"; kill -SEGV $$; fi",
        );
        let pool = WorkerPool::new();
        let first = pool
            .run(
                &helper,
                Job::Size,
                File::open(png(dir.path(), 4, 4)).unwrap(),
                SIZE_TIMEOUT,
                parse_size,
            )
            .unwrap_err();
        assert_eq!(first.to_string(), STOPPED);
        assert!(pool.idle.lock().unwrap().is_empty());
        let size = pool
            .run(
                &helper,
                Job::Size,
                File::open(png(dir.path(), 4, 4)).unwrap(),
                SIZE_TIMEOUT,
                parse_size,
            )
            .unwrap();
        assert_eq!(size, (2, 2));
        assert_eq!(pool.idle.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_hung_worker_is_replaced_after_a_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let helper = fake_pool_helper(
            dir.path(),
            "if [ ! -e \"$MARKER\" ]; then : > \"$MARKER\"; exec sleep 10; fi",
        );
        let pool = WorkerPool::new();
        let error = pool
            .run(
                &helper,
                Job::Size,
                File::open(png(dir.path(), 4, 4)).unwrap(),
                Duration::from_millis(200),
                parse_size,
            )
            .unwrap_err();
        assert!(error.to_string().contains("took too long"), "{error}");
        assert!(dir.path().join("first").exists());
        assert!(pool.idle.lock().unwrap().is_empty());
        let size = pool
            .run(
                &helper,
                Job::Size,
                File::open(png(dir.path(), 4, 4)).unwrap(),
                Duration::from_secs(5),
                parse_size,
            )
            .unwrap();
        assert_eq!(size, (2, 2));
        assert_eq!(pool.idle.lock().unwrap().len(), 1);
    }

    #[test]
    fn rgba_wire_decode_handles_arbitrary_and_mutated_bytes() {
        use tear_pbt::prelude::*;

        const RUNS: usize = 300;

        let valid = Rgba::animated(2, 2, vec![7; 32], vec![20, 40], 16)
            .unwrap()
            .encode();
        let mutated = gens::tuple((gens::usize_range(0..=valid.len()), gens::bytes_len(0..=32)))
            .map(move |(cut, patch)| {
                let mut bytes = valid.clone();
                bytes.truncate(cut.min(bytes.len()));
                bytes.extend_from_slice(&patch);
                bytes
            });
        let payload = gens::frequency([(3, mutated), (3, gens::bytes_len(0..=256))]);
        let max_px = gens::constant_from([0u32, 1, 16, 256, u32::MAX]);

        property((payload, max_px), |_, (bytes, max_px)| {
            if let Ok(rgba) = Rgba::decode(bytes, max_px) {
                prop_assert!(rgba.width >= 1 && rgba.width <= max_px);
                prop_assert!(rgba.height >= 1 && rgba.height <= max_px);
                prop_assert_eq!(rgba.pixels.len(), rgba.frame_bytes() * rgba.frame_count());
                let again = Rgba::decode(rgba.clone().encode(), max_px).unwrap();
                prop_assert_eq!(again, rgba);
            }
        })
        .id("fuzz-worker-rgba-wire-decode")
        .runs(RUNS)
        .failure_dir("none")
        .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
        .check();
    }
}
