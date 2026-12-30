//! Checks the MP4 reader against ffmpeg's. ffmpeg writes test videos in several layouts, and
//! for each one, every frame's place, size, time and keyframe flag must match what ffprobe
//! reports. Runs on Windows. Without ffmpeg the tests fail, unless told to skip: see [`WITHOUT`].

#![cfg(windows)]

use std::convert::Infallible;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::num::ParseIntError;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::str::FromStr;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use black_hevc::mp4::{HevcConfig, Sample, Video, nal_units};
use black_hevc::nal::NalHeader;
use black_hevc::params::{ParamSets, Pps, Sps};
use black_hevc::picture::{self, Picture};
use black_hevc::slice::SliceHeader;
use black_hevc::slice_data::{CodingUnit, PictureParser, Sink, TransformBlock};
use black_hevc::still;
use black_hevc::{Error, Syntax};

/// Names what this machine may lack: `ffmpeg` skips the tests that need it, where it is missing.
const WITHOUT: &str = "BLACK_HEVC_TESTS_WITHOUT";

/// Whether a test that needs ffmpeg can run. Where it can't, the test fails, unless [`WITHOUT`]
/// allows skipping it.
fn have_ffmpeg() -> bool {
	let Err(missing) = look_for_ffmpeg() else {
		return true;
	};
	assert!(
		std::env::var_os(WITHOUT).is_some_and(|v| v == "ffmpeg"),
		"{missing}. This test needs ffmpeg and ffprobe on PATH, with libx264 and libx265: winget install Gyan.FFmpeg has them all. \
		 {WITHOUT}=ffmpeg skips the test instead"
	);
	show_skip(&missing);
	false
}

/// Look for ffmpeg, ffprobe and the encoders that must be there; the error says what is missing.
fn look_for_ffmpeg() -> Result<(), String> {
	let run = |command: &mut Command| {
		let out = output_within(command, LIMIT)?;
		if out.status.success() { Ok(out.stdout) } else { Err(format!("{command:?} failed: {}", String::from_utf8_lossy(&out.stderr))) }
	};
	run(Command::new("ffprobe").arg("-version"))?;
	let encoders = run(Command::new("ffmpeg").args(["-hide_banner", "-encoders"]))?;
	let encoders = String::from_utf8_lossy(&encoders);
	for needed in ["libx264", "libx265"] {
		// A line is the encoder's flags, its name, and what it is.
		if !encoders.lines().any(|l| l.split_whitespace().nth(1) == Some(needed)) {
			return Err(format!("ffmpeg has no encoder {needed}"));
		}
	}
	Ok(())
}

/// Say that a test, or a case of it, was skipped. cargo test hides what `eprintln!` writes in a
/// test that passes, but not this.
fn show_skip(what: &str) {
	let thread = std::thread::current(); // named after its test
	let line = format!("skipped in {}: {what}\n", thread.name().unwrap_or("a test"));
	// In one write, so that no other test's output lands inside the line.
	io::stderr().write_all(line.as_bytes()).expect("stderr takes a line");
}

/// A new directory for one test's files, removed when the test ends, also by a panic. The tests
/// run in parallel and encode the same cases, so what they write must not share a name.
struct Scratch(PathBuf);

impl Scratch {
	fn new(test: &str) -> Scratch {
		// A killed run leaves its directories, and Windows gives its process id out again.
		for n in 0..1000 {
			let dir = std::env::temp_dir().join(format!("black-hevc-{}-{test}-{n}", std::process::id()));
			match std::fs::create_dir(&dir) {
				Ok(()) => return Scratch(dir),
				Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
				Err(e) => panic!("making {}: {e}", dir.display()),
			}
		}
		panic!("a thousand directories of {test} are left in {}", std::env::temp_dir().display());
	}

	fn file(&self, name: &str) -> PathBuf {
		self.0.join(name)
	}
}

impl Drop for Scratch {
	fn drop(&mut self) {
		// Not a panic: during another one it would abort the run.
		if let Err(e) = std::fs::remove_dir_all(&self.0) {
			eprintln!("{} is left behind: {e}", self.0.display());
		}
	}
}

#[test]
fn a_panic_removes_the_tests_directory() {
	let mut made = PathBuf::new();
	let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		let dir = Scratch::new("panic");
		made.clone_from(&dir.0);
		let _open = File::create(dir.file("video.mp4")).unwrap();
		panic!("on purpose");
	}));
	assert!(result.is_err() && made.is_absolute());
	assert!(!made.try_exists().unwrap(), "{} is still there", made.display());
}

/// How long one run of ffmpeg or ffprobe may take. The slowest here takes under a second with all
/// tests in parallel; but hevc_amf once hung for over 6 minutes, on two cores.
const LIMIT: Duration = Duration::from_secs(60);

/// Run ffmpeg or ffprobe to its end, whether it succeeds or not.
fn output(command: &mut Command) -> Output {
	output_within(command, LIMIT).unwrap_or_else(|e| panic!("{e}"))
}

/// Run a command to its end, or kill it once `limit` has passed. An error says which command.
fn output_within(command: &mut Command, limit: Duration) -> Result<Output, String> {
	let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("running {command:?}: {e}"))?;
	// Both pipes are read while waiting: a full one would stop the command. They close when it
	// ends, so waiting for that is waiting for the command, which std can't do with a limit.
	let (open, closed) = mpsc::channel();
	let stdout = read_to_close(child.stdout.take().expect("stdout is piped"), open.clone());
	let stderr = read_to_close(child.stderr.take().expect("stderr is piped"), open);
	let in_time = closed.recv_timeout(limit) != Err(RecvTimeoutError::Timeout);
	if !in_time {
		child.kill().map_err(|e| format!("{command:?} still ran after {limit:?}, and can't be killed: {e}"))?;
	}
	let status = child.wait().map_err(|e| format!("waiting for {command:?}: {e}"))?;
	let read = |pipe: JoinHandle<io::Result<Vec<u8>>>| pipe.join().expect("reading doesn't panic").map_err(|e| format!("reading from {command:?}: {e}"));
	let out = Output { status, stdout: read(stdout)?, stderr: read(stderr)? };
	if in_time { Ok(out) } else { Err(format!("{command:?} still ran after {limit:?}, and was killed. {}", String::from_utf8_lossy(&out.stderr))) }
}

/// Read a pipe until it closes, on a thread of its own, and drop `open` then.
fn read_to_close(mut pipe: impl Read + Send + 'static, open: mpsc::Sender<Infallible>) -> JoinHandle<io::Result<Vec<u8>>> {
	std::thread::spawn(move || {
		let mut all = Vec::new();
		let read = pipe.read_to_end(&mut all); // no limit: ffmpeg's own output, for a limited time
		drop(open);
		read.map(|_| all)
	})
}

#[test]
fn a_command_that_never_ends_is_killed_at_the_limit() {
	let dir = Scratch::new("limit");
	let limit = Duration::from_secs(1);
	let start = Instant::now();
	let error = output_within(Command::new("ping").args(["-t", "127.0.0.1"]).current_dir(&dir.0), limit).unwrap_err();
	assert!(start.elapsed() >= limit, "gave up after {:?}", start.elapsed());
	assert!(error.contains(r#""ping" "-t" "127.0.0.1""#) && error.contains("1s"), "{error}");
	// Windows removes no directory that a running process works in, so this shows ping is gone.
	std::fs::remove_dir(&dir.0).unwrap();
	std::fs::create_dir(&dir.0).unwrap();
}

/// ffmpeg's moving test pattern, as the encoders get it.
struct Pattern {
	size: &'static str,
	seconds: &'static str,
	filter: Option<&'static str>,
}

/// Encode `pattern` with ffmpeg as `name`.mp4; `args` choose the codec and layout. `None` if
/// the encoder failed and isn't `required`.
fn encode(dir: &Scratch, name: &str, pattern: &Pattern, args: &[impl AsRef<OsStr>], required: bool) -> Option<PathBuf> {
	let path = dir.file(&format!("{name}.mp4"));
	let source = format!("testsrc2=size={}:rate=24", pattern.size);
	let out = output(
		Command::new("ffmpeg")
			.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-f", "lavfi", "-i", &source, "-t", pattern.seconds])
			.args(pattern.filter.map(|f| ["-vf", f]).iter().flatten())
			.args(args)
			.arg("-y")
			.arg(&path),
	);
	if out.status.success() {
		return Some(path);
	}
	let errors = String::from_utf8_lossy(&out.stderr);
	assert!(!required, "ffmpeg failed on {name}: {errors}");
	show_skip(&format!("{name}: {}", errors.lines().last().unwrap_or("")));
	None
}

/// An 8-second test video, by an encoder that must be there.
fn make(dir: &Scratch, name: &str, args: &[&str]) -> PathBuf {
	let pattern = Pattern { size: "192x108", seconds: "8", filter: None };
	encode(dir, name, &pattern, args, true).expect("encode fails itself when a required encoder does")
}

fn ffprobe(path: &Path, entries: &str) -> String {
	let out = output(Command::new("ffprobe").args(["-v", "error", "-select_streams", "v:0", "-show_entries", entries, "-of", "compact=p=0"]).arg(path));
	assert!(out.status.success(), "ffprobe failed: {}", String::from_utf8_lossy(&out.stderr));
	String::from_utf8(out.stdout).expect("ffprobe writes numbers and flags, which are ASCII")
}

/// The value of `key` in one line of ffprobe's `key=value|key=value` output.
fn field<'a>(line: &'a str, key: &str) -> &'a str {
	line.split('|').find_map(|kv| kv.strip_prefix(key)?.strip_prefix('=')).unwrap_or_else(|| panic!("no {key} in {line}"))
}

/// [`field`], as a number.
fn number<T: FromStr<Err = ParseIntError>>(line: &str, key: &str) -> T {
	field(line, key).parse().unwrap_or_else(|e| panic!("{key} in {line}: {e}"))
}

fn open(path: &Path) -> File {
	File::open(path).unwrap_or_else(|e| panic!("opening {}: {e}", path.display()))
}

fn read_video(path: &Path) -> Video {
	Video::read(&mut open(path)).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
}

/// An HEVC video, open to read its frames, with the parameter sets from its index.
struct Hevc {
	file: File,
	video: Video,
	config: HevcConfig,
	params: ParamSets,
}

impl Hevc {
	fn open(path: &Path) -> Hevc {
		let video = read_video(path);
		let config = video.hevc().unwrap_or_else(|e| panic!("{}: {e}", path.display()));
		let mut params = ParamSets::new();
		for nal in &config.nal_units {
			add(&mut params, nal);
		}
		Hevc { file: open(path), video, config, params }
	}
}

/// Keep a parameter set, from the index or sent with a frame.
fn add(params: &mut ParamSets, nal: &[u8]) {
	params.add(nal).unwrap_or_else(|e| panic!("a parameter set of ffmpeg's: {e}"));
}

fn frame(file: &mut File, sample: &Sample) -> Vec<u8> {
	sample.read(file).unwrap_or_else(|e| panic!("reading the frame at {}: {e}", sample.offset))
}

fn units<'a>(frame: &'a [u8], config: &HevcConfig) -> Vec<&'a [u8]> {
	nal_units(frame, config.length_size).unwrap_or_else(|e| panic!("a frame's NAL units: {e}"))
}

fn nal_header(nal: &[u8]) -> NalHeader {
	NalHeader::parse(nal).unwrap_or_else(|e| panic!("a NAL unit's header: {e}"))
}

/// Compare every sample with ffprobe's packets, and return the video.
fn check(path: &Path) -> Video {
	let video = read_video(path);
	let time_base = ffprobe(path, "stream=time_base");
	assert_eq!(field(time_base.trim(), "time_base"), format!("1/{}", video.timescale));
	let packets = ffprobe(path, "packet=pts,dts,size,pos,flags");
	let want: Vec<(u64, u32, i64, bool)> =
		packets.lines().map(|p| (number(p, "pos"), number(p, "size"), number(p, "pts"), field(p, "flags").contains('K'))).collect();
	let got: Vec<(u64, u32, i64, bool)> = video.samples().iter().map(|s| (s.offset, s.size, s.time, s.keyframe)).collect();
	assert!(want.len() > 100, "{} packets", want.len());
	assert_eq!(got, want, "{}", path.display());
	video
}

/// Each HEVC keyframe holds an IRAP picture (NAL unit types 16 to 23), and no other frame does.
fn check_hevc_keyframes(path: &Path) {
	let Hevc { mut file, video, config, .. } = Hevc::open(path);
	let types: Vec<u8> = config.nal_units.iter().map(|n| n[0] >> 1 & 0x3F).collect();
	assert!(types.contains(&32) && types.contains(&33) && types.contains(&34), "VPS, SPS and PPS: {types:?}");
	for s in video.samples() {
		let data = frame(&mut file, s);
		let irap = units(&data, &config).iter().any(|n| (16..=23).contains(&(n[0] >> 1 & 0x3F)));
		assert_eq!(irap, s.keyframe, "the frame at {}", s.offset);
	}
}

#[test]
fn reads_what_ffmpeg_writes() {
	if !have_ffmpeg() {
		return;
	}
	let dir = Scratch::new("layouts");
	let x265 = |params: &str| ["-c:v", "libx265", "-x265-params"].into_iter().map(String::from).chain([format!("log-level=error:{params}")]).collect::<Vec<_>>();
	let cases: Vec<(&str, Vec<String>, &[&str])> = vec![
		// Open GOPs (CRA keyframes) and B-frames, index at the end: like most films.
		("open-gop", x265("keyint=48:min-keyint=12:bframes=4"), &["-tag:v", "hvc1"]),
		// Closed GOPs (IDR keyframes), index first, parameter sets also in the frames.
		("closed-gop", x265("keyint=30:open-gop=0:bframes=2"), &["-tag:v", "hev1", "-movflags", "+faststart"]),
		// Starting 1.5 seconds in: an empty edit before the video.
		("delayed", x265("keyint=24"), &["-tag:v", "hvc1", "-output_ts_offset", "1.5"]),
	];
	for (name, codec, layout) in &cases {
		let args: Vec<&str> = codec.iter().map(String::as_str).chain(layout.iter().copied()).collect();
		let path = make(&dir, name, &args);
		let video = check(&path);
		assert_eq!((video.width, video.height), (192, 108));
		check_hevc_keyframes(&path);
		let first_key = video.samples().iter().filter(|s| s.keyframe).map(|s| s.time).min().unwrap();
		assert_eq!(video.keyframe_at(0.0).unwrap().time, first_key);
		let k = video.keyframe_at(5.0).unwrap();
		assert!(k.keyframe && k.time <= 5 * video.timescale as i64, "{name}: {k:?}");
	}

	// H.264: the samples read the same, but it isn't HEVC.
	let path = make(&dir, "h264", &["-c:v", "libx264", "-g", "40"]);
	let video = check(&path);
	assert_eq!(&video.codec, b"avc1");
	assert!(matches!(video.hevc(), Err(Error::Unsupported(_))));

	let path = make(&dir, "fragmented", &["-c:v", "libx265", "-x265-params", "log-level=error", "-movflags", "frag_keyframe+empty_moov"]);
	assert!(matches!(Video::read(&mut File::open(&path).unwrap()), Err(Error::Unsupported(_))));
}

/// Syntax elements as ffmpeg traces them: bit position, name, value.
type Trace = Vec<(usize, String, i64)>;

/// What ffmpeg's `trace_headers` filter reads from the first `frames` frames, by section
/// (such as "Sequence Parameter Set"): each syntax element's bit position, name and value.
fn ffmpeg_trace(path: &Path, frames: usize) -> Vec<(String, Trace)> {
	let out = output(
		Command::new("ffmpeg")
			.args(["-hide_banner", "-nostdin", "-i"])
			.arg(path)
			.args(["-map", "0:v", "-c", "copy", "-frames:v", &frames.min(1 << 30).to_string()])
			.args(["-bsf:v", "trace_headers", "-f", "null", "-"]),
	);
	assert!(out.status.success(), "ffmpeg's trace failed: {}", String::from_utf8_lossy(&out.stderr));
	let mut sections: Vec<(String, Trace)> = Vec::new();
	for line in String::from_utf8_lossy(&out.stderr).lines() {
		let Some(rest) = line.strip_prefix("[trace_headers @ ").and_then(|l| l.split_once("] ")).map(|(_, r)| r) else {
			continue;
		};
		let words: Vec<&str> = rest.split_whitespace().collect();
		match words[0].parse::<usize>() {
			Ok(pos) => {
				let value = words[words.len() - 1].parse().unwrap_or_else(|e| panic!("the value in ffmpeg's {rest}: {e}"));
				let (_, elements) = sections.last_mut().unwrap_or_else(|| panic!("ffmpeg's trace starts without a section: {rest}"));
				elements.push((pos, words[1].to_string(), value));
			}
			Err(_) => sections.push((rest.trim().to_string(), Vec::new())),
		}
	}
	sections
}

/// Every element we read must be one ffmpeg read at the same bit, with the same value, and we
/// must read every element ffmpeg did, except the profile's constraint flags, which we skip.
fn compare(what: &str, ours: &[Syntax], theirs: &[(usize, String, i64)]) {
	let base = |n: &str| n.split_once('[').map_or(n, |(base, _)| base).to_string();
	let by_pos: std::collections::HashMap<usize, &(usize, String, i64)> = theirs.iter().map(|t| (t.0, t)).collect();
	for s in ours {
		let Some(t) = by_pos.get(&s.pos) else { panic!("{what}: we read {} at bit {}, where ffmpeg read nothing", s.name, s.pos) };
		assert_eq!((base(&s.name), s.value), (base(&t.1), t.2), "{what}: at bit {}", s.pos);
	}
	let ours_at: std::collections::HashSet<usize> = ours.iter().map(|s| s.pos).collect();
	for t in theirs.iter().filter(|t| !ours_at.contains(&t.0)) {
		assert!(t.1.starts_with("general_") || t.1.starts_with("sub_layer_"), "{what}: ffmpeg read {} at bit {}, which we skipped", t.1, t.0);
	}
}

#[test]
fn parameter_sets_match_ffmpegs_trace() {
	if !have_ffmpeg() {
		return;
	}
	let dir = Scratch::new("params");
	let x265 = |params: &str, pix: &str| -> Vec<String> {
		["-pix_fmt", pix, "-c:v", "libx265", "-x265-params"].into_iter().map(String::from).chain([format!("log-level=error:{params}")]).collect()
	};
	let hardware = |codec: &str, extra: &[&str]| -> Vec<String> { ["-c:v", codec].iter().chain(extra).map(|s| s.to_string()).collect() };
	let cases: Vec<(&str, Vec<String>, bool)> = vec![
		("x265", x265("", "yuv420p"), true),
		("x265-tools", x265("scaling-list=default:amp=1:rect=1:sao=0:signhide=0:strong-intra-smoothing=0:tskip=1:constrained-intra=1", "yuv420p"), true),
		("x265-sizes", x265("ctu=32:min-cu-size=16:tu-intra-depth=3:tu-inter-depth=2:max-tu-size=16:wpp=0:cu-lossless=1", "yuv420p"), true),
		("x265-small-ctu", x265("ctu=16:min-cu-size=8:max-tu-size=8:deblock=-2,3:cbqpoffs=3:crqpoffs=-4", "yuv420p"), true),
		(
			"x265-vui",
			x265(
				"hrd=1:vbv-bufsize=2000:vbv-maxrate=1000:colorprim=bt709:transfer=bt709:colormatrix=bt709:range=full:sar=3:overscan=show:chromaloc=2:videoformat=pal",
				"yuv420p",
			),
			true,
		),
		("x265-lossless", x265("lossless=1", "yuv420p"), true),
		("x265-10bit", x265("", "yuv420p10le"), true),
		("x265-422", x265("", "yuv422p10le"), true),
		("x265-444", x265("", "yuv444p"), true),
		("x265-gray", x265("", "gray"), true),
		("nvenc", hardware("hevc_nvenc", &[]), false),
		("nvenc-10bit", hardware("hevc_nvenc", &["-pix_fmt", "p010le"]), false),
		("amf", hardware("hevc_amf", &[]), false),
		("vulkan", hardware("hevc_vulkan", &["-init_hw_device", "vulkan", "-vf", "format=nv12,hwupload"]), false),
	];
	for (name, args, required) in cases {
		let Some(path) = encode(&dir, name, &Pattern { size: "256x144", seconds: "0.5", filter: None }, &args, required) else {
			continue;
		};
		let config = read_video(&path).hevc().unwrap();
		let theirs = ffmpeg_trace(&path, 1);
		let section = |title: &str| &theirs.iter().find(|s| s.0 == title).unwrap_or_else(|| panic!("{name}: no {title} in ffmpeg's trace")).1;
		let nal = |kind: u8| config.nal_units.iter().find(|n| n[0] >> 1 & 0x3F == kind).unwrap();
		let (sps, trace) = Sps::trace(nal(33));
		let sps = sps.unwrap_or_else(|e| panic!("{name}: {e}"));
		compare(&format!("{name} SPS"), &trace, section("Sequence Parameter Set"));
		let (pps, trace) = Pps::trace(nal(34));
		pps.unwrap_or_else(|e| panic!("{name}: {e}"));
		compare(&format!("{name} PPS"), &trace, section("Picture Parameter Set"));
		let [left, right, top, bottom] = sps.crop;
		assert_eq!((sps.width - left - right, sps.height - top - bottom), (256, 144), "{name}: the picture after cropping");
		eprintln!("{name}: {} SPS and {} PPS elements match", section("Sequence Parameter Set").len(), section("Picture Parameter Set").len());
	}
}

/// Compare the slice headers of the first `frames` frames with ffmpeg's; returns how many.
fn check_slices(name: &str, path: &Path, frames: usize) -> usize {
	let Hevc { mut file, video, config, mut params } = Hevc::open(path);
	let theirs: Vec<Trace> = ffmpeg_trace(path, frames).into_iter().filter(|s| s.0 == "Slice Segment Header").map(|s| s.1).collect();
	let mut ours = Vec::new();
	for s in video.samples().iter().take(frames) {
		let data = frame(&mut file, s);
		let mut previous: Option<SliceHeader> = None;
		for nal in units(&data, &config) {
			let h = nal_header(nal);
			if h.is_slice() && h.layer == 0 {
				let (header, trace) = SliceHeader::trace(nal, &params, previous.as_ref());
				previous = Some(header.unwrap_or_else(|e| panic!("{name}: slice {}: {e}", ours.len())));
				ours.push(trace);
			} else {
				add(&mut params, nal); // parameter sets sent with the frames
			}
		}
	}
	assert_eq!(ours.len(), theirs.len(), "{name}: slice count");
	for (i, (o, t)) in ours.iter().zip(&theirs).enumerate() {
		compare(&format!("{name} slice {i}"), o, t);
	}
	ours.len()
}

#[test]
fn slice_headers_match_ffmpegs_trace() {
	if !have_ffmpeg() {
		return;
	}
	let dir = Scratch::new("slices");
	let x265 =
		|params: &str| -> Vec<String> { ["-c:v", "libx265", "-x265-params"].into_iter().map(String::from).chain([format!("log-level=error:{params}")]).collect() };
	let hardware = |codec: &str, extra: &[&str]| -> Vec<String> { ["-c:v", codec].iter().chain(extra).map(|s| s.to_string()).collect() };
	let cases: Vec<(&str, Vec<String>, bool)> = vec![
		("x265", x265("keyint=24:bframes=4"), true),
		("x265-idr", x265("keyint=12:open-gop=0:bframes=0:ref=3"), true),
		("x265-slices", x265("slices=3:weightb=1:max-merge=2:temporal-mvp=0"), true),
		("x265-no-wpp", x265("wpp=0:sao=0:deblock=-1,1:b-pyramid=0:bframes=8:ref=5"), true),
		("x265-headers", x265("repeat-headers=1:no-deblock=1:lossless=1"), true),
		("x265-10bit", [&["-pix_fmt".to_string(), "yuv420p10le".to_string()][..], &x265("keyint=20")].concat(), true),
		("nvenc", hardware("hevc_nvenc", &["-bf", "3"]), false),
		("amf", hardware("hevc_amf", &[]), false),
		("vulkan", hardware("hevc_vulkan", &["-init_hw_device", "vulkan", "-vf", "format=nv12,hwupload"]), false),
	];
	for (name, args, required) in cases {
		let Some(path) = encode(&dir, name, &Pattern { size: "256x144", seconds: "3", filter: None }, &args, required) else {
			continue;
		};
		let n = check_slices(name, &path, usize::MAX);
		eprintln!("{name}: {n} slice headers match");
	}
}

/// The same for a video of your own: `BLACK_HEVC_VIDEO=<path> ... --ignored`, first 1000 frames.
#[test]
#[ignore]
fn slice_headers_of_a_real_video() {
	let path = std::env::var("BLACK_HEVC_VIDEO").expect("set BLACK_HEVC_VIDEO to a video's path");
	let n = check_slices("the video", Path::new(&path), 1000);
	eprintln!("{n} slice headers match");
}

#[derive(Default)]
struct Coverage {
	cu_area: u64,
	luma_area: u64,
	blocks: u64,
}

impl Sink for Coverage {
	fn transform_block(&mut self, tb: &TransformBlock) {
		self.blocks += 1;
		if tb.c_idx == 0 {
			self.luma_area += 1 << (2 * tb.log2_size);
		}
	}

	fn coding_unit(&mut self, cu: &CodingUnit) {
		self.cu_area += 1 << (2 * cu.log2_size);
	}
}

/// Each NAL unit byte's index in the RBSP.
fn rbsp_of_nal(nal: &[u8]) -> Vec<usize> {
	let (mut map, mut zeros, mut r) = (Vec::new(), 0, 0);
	for &b in nal {
		map.push(r);
		if zeros >= 2 && b == 3 {
			zeros = 0;
			continue;
		}
		zeros = if b == 0 { zeros + 1 } else { 0 };
		r += 1;
	}
	map.push(r);
	map
}

/// Read every keyframe's slice data: each slice must end at its last byte, each wavefront row
/// start at its entry point, and the coding units and luma blocks cover the picture once.
/// Returns how many keyframes and transform blocks.
fn check_keyframes(name: &str, path: &Path) -> (usize, u64) {
	let Hevc { mut file, video, config, mut params } = Hevc::open(path);
	let (mut pictures, mut blocks) = (0, 0);
	for key in video.samples().iter().filter(|s| s.keyframe) {
		let data = frame(&mut file, key);
		let units = units(&data, &config);
		for nal in &units {
			if !nal_header(nal).is_slice() {
				add(&mut params, nal);
			}
		}
		let mut sink = Coverage::default();
		let mut picture: Option<PictureParser> = None;
		let mut previous: Option<SliceHeader> = None;
		for nal in units {
			let h = nal_header(nal);
			if !h.is_slice() || h.layer != 0 {
				continue;
			}
			let header = SliceHeader::parse(nal, &params, previous.as_ref()).unwrap_or_else(|e| panic!("{name}: keyframe at {}: {e}", key.offset));
			let (pps, sps) = params.get(u32::from(header.pps_id)).expect("the slice's header was read with this PPS");
			let parser = picture.get_or_insert_with(|| PictureParser::new(sps, pps).unwrap_or_else(|e| panic!("{name}: {e}")));
			let rbsp = black_hevc::rbsp(nal);
			let stats = parser.slice(&header, &rbsp, &mut sink).unwrap_or_else(|e| panic!("{name}: keyframe at {}: {e}", key.offset));
			let map = rbsp_of_nal(nal);
			let start = map.iter().position(|&r| r == header.data_offset).expect("the slice data starts inside its NAL unit");
			let want: Vec<usize> = std::iter::once(header.data_offset).chain(header.entry_points.iter().map(|&e| map[start + e as usize])).collect();
			assert_eq!(stats.substreams, want, "{name}: wavefront rows");
			previous = Some(header);
		}
		let (Some(last), Some(picture)) = (previous, picture) else { panic!("{name}: no slice in the keyframe at {}", key.offset) };
		let (_, sps) = params.get(u32::from(last.pps_id)).expect("the last slice was read with this PPS");
		let area = u64::from(sps.width) * u64::from(sps.height);
		assert!(picture.complete(), "{name}: every CTB");
		assert_eq!((sink.cu_area, sink.luma_area), (area, area), "{name}: coverage");
		pictures += 1;
		blocks += sink.blocks;
	}
	(pictures, blocks)
}

/// The encoder setups for the slice data and pixel checks: name, ffmpeg arguments, and whether
/// the encoder must be there (the hardware ones may not be, or may refuse the tiny size).
fn encoder_cases() -> Vec<(&'static str, Vec<String>, bool)> {
	let x265 = |params: &str, pix: &str| -> Vec<String> {
		["-pix_fmt", pix, "-c:v", "libx265", "-x265-params"].into_iter().map(String::from).chain([format!("log-level=error:keyint=4:{params}")]).collect()
	};
	let hardware = |codec: &str, extra: &[&str]| -> Vec<String> { ["-c:v", codec, "-g", "4"].iter().chain(extra).map(|s| s.to_string()).collect() };
	vec![
		("x265", x265("", "yuv420p"), true),
		("slices", x265("open-gop=0:slices=3:signhide=0:tskip=1", "yuv420p"), true),
		("no-wpp", x265("wpp=0:open-gop=0", "yuv420p"), true),
		("small-blocks", x265("ctu=16:min-cu-size=8:tu-intra-depth=3:tu-inter-depth=1:max-tu-size=8", "yuv420p"), true),
		("quant-groups", x265("ctu=32:qg-size=8:aq-mode=3:aq-strength=2:rdoq-level=2:psy-rdoq=4", "yuv420p"), true),
		("lossless", x265("lossless=1", "yuv420p"), true),
		("cu-lossless", x265("cu-lossless=1:crf=10", "yuv420p"), true),
		("scaling-lists", x265("scaling-list=default:sao=0:crf=5", "yuv420p"), true),
		("chroma-offsets", x265("cbqpoffs=-5:crqpoffs=7:tskip=1:crf=8", "yuv420p"), true),
		("no-strong-smoothing", x265("strong-intra-smoothing=0:crf=35", "yuv420p"), true),
		("422", x265("tskip=1", "yuv422p"), true),
		("444", x265("tu-intra-depth=3:cbqpoffs=3", "yuv444p"), true),
		("gray", x265("", "gray"), true),
		("10bit", x265("crf=2", "yuv420p10le"), true),
		("444-10bit", x265("", "yuv444p10le"), true),
		("nvenc", hardware("hevc_nvenc", &[]), false),
		("amf", hardware("hevc_amf", &[]), false),
		("vulkan", hardware("hevc_vulkan", &["-init_hw_device", "vulkan", "-vf", "noise=alls=30:allf=t,format=nv12,hwupload"]), false),
	]
}

/// Encode a second of noisy test pattern at 200x120, or `None` if an optional encoder failed.
/// (The GPU uploads add their own noise.)
fn encode_case(dir: &Scratch, name: &str, args: &[String], required: bool) -> Option<PathBuf> {
	let gpu = args.iter().any(|a| a.contains("hwupload"));
	let pattern = Pattern { size: "200x120", seconds: "1", filter: (!gpu).then_some("noise=alls=30:allf=t") };
	encode(dir, name, &pattern, args, required)
}

/// The same second without noise, which makes any two ways of interpolating chroma differ a lot.
const QUIET: Pattern = Pattern { size: "200x120", seconds: "1", filter: None };

#[test]
fn keyframes_read_to_the_end() {
	if !have_ffmpeg() {
		return;
	}
	let dir = Scratch::new("read");
	for (name, args, required) in encoder_cases() {
		let Some(path) = encode_case(&dir, name, &args, required) else {
			continue;
		};
		let (pictures, blocks) = check_keyframes(name, &path);
		assert!(pictures >= 4, "{name}: {pictures} keyframes");
		eprintln!("{name}: {pictures} keyframes, {blocks} transform blocks, read to the end");
	}
}

/// ffmpeg's pixel format for a picture's layout.
fn pix_fmt(pic: &Picture) -> String {
	let base = ["gray", "yuv420p", "yuv422p", "yuv444p"][pic.chroma_format as usize];
	match pic.bit_depth_luma {
		8 => base.to_string(),
		d => format!("{base}{d}le"),
	}
}

/// Decode every keyframe, and write each one out as a raw HEVC stream of its own for ffmpeg (a
/// CRA marked as a BLA, so it starts a new sequence). `check` gets the keyframe's number, our
/// picture and the stream's path. Returns how many keyframes.
fn each_keyframe(dir: &Scratch, name: &str, path: &Path, mut check: impl FnMut(usize, &Picture, &Path)) -> usize {
	let Hevc { mut file, video, config, mut params } = Hevc::open(path);
	let hevc = dir.file("keyframe.hevc");
	let mut count = 0;
	for key in video.samples().iter().filter(|s| s.keyframe) {
		let data = frame(&mut file, key);
		let units = units(&data, &config);
		let pic = picture::decode(&mut params, &units).unwrap_or_else(|e| panic!("{name}: keyframe {count}: {e}"));
		let mut stream = Vec::new();
		for nal in config.nal_units.iter().map(Vec::as_slice).chain(units) {
			stream.extend([0, 0, 0, 1]);
			if nal[0] >> 1 == 21 {
				stream.push((nal[0] & 0x81) | 17 << 1);
				stream.extend(&nal[1..]);
			} else {
				stream.extend(nal);
			}
		}
		std::fs::write(&hevc, stream).unwrap_or_else(|e| panic!("writing {}: {e}", hevc.display()));
		check(count, &pic, &hevc);
		count += 1;
	}
	count
}

/// ffmpeg's decode of one keyframe's stream, with its loop filters skipped (ours aren't done
/// yet), through `filter` if there is one, as `pix_fmt` raw video.
fn ffmpeg_decode(name: &str, hevc: &Path, filter: Option<&str>, pix_fmt: &str) -> Vec<u8> {
	let out = output(
		Command::new("ffmpeg")
			.args(["-hide_banner", "-loglevel", "error", "-nostdin"])
			.args(["-skip_loop_filter", "all", "-i"])
			.arg(hevc)
			.args(filter.map(|f| ["-vf", f]).iter().flatten())
			.args(["-f", "rawvideo", "-pix_fmt", pix_fmt, "-"]),
	);
	assert!(out.status.success(), "{name}: ffmpeg failed: {}", String::from_utf8_lossy(&out.stderr));
	out.stdout
}

/// Every keyframe's shown samples must match ffmpeg's exactly. Returns how many keyframes.
fn check_pixels(dir: &Scratch, name: &str, path: &Path) -> usize {
	each_keyframe(dir, name, path, |count, pic, hevc| {
		let out = ffmpeg_decode(name, hevc, None, &pix_fmt(pic));
		let mut theirs = out.as_slice();
		for c in 0..pic.planes.len() {
			let (w, h, ours) = pic.cropped(c);
			let wide = if c == 0 { pic.bit_depth_luma } else { pic.bit_depth_chroma } > 8;
			let size = ours.len() * if wide { 2 } else { 1 };
			assert!(theirs.len() >= size, "{name}: keyframe {count}: ffmpeg's is short");
			let (plane, rest) = theirs.split_at(size);
			theirs = rest;
			for (i, &s) in ours.iter().enumerate() {
				let t = if wide { u16::from_le_bytes([plane[2 * i], plane[2 * i + 1]]) } else { u16::from(plane[i]) };
				assert_eq!(s, t, "{name}: keyframe {count}, plane {c} of {w}x{h} at ({}, {})", i % w as usize, i / w as usize);
			}
		}
		assert!(theirs.is_empty(), "{name}: ffmpeg decoded more than one picture");
	})
}

/// Every keyframe as RGB, fitting in `max` by `max`, must be close to ffmpeg's conversion with
/// the same matrix and range, chroma placed where H.265 puts it by default (ffmpeg would
/// centre it across) and its bilinear scaling: returns the largest difference in any channel
/// of any pixel, and the mean difference, over all keyframes.
fn check_colours(dir: &Scratch, name: &str, path: &Path, max: u32) -> (u8, f64) {
	let (mut largest, mut total, mut n) = (0, 0u64, 0u64);
	each_keyframe(dir, name, path, |count, pic, hevc| {
		let ours = still::rgb(pic, max);
		let matrix = match pic.colour.matrix {
			1 => "bt709",
			4 => "fcc",
			5 | 6 => "bt601",
			7 => "smpte240m",
			9 | 10 => "bt2020",
			_ if pic.height >= 720 => "bt709",
			_ => "bt601",
		};
		let range = if pic.colour.full_range { "pc" } else { "tv" };
		let filter =
			format!("scale={}:{}:flags=bilinear+accurate_rnd+full_chroma_int:in_color_matrix={matrix}:in_range={range}:in_chroma_loc=left", ours.width, ours.height);
		let theirs = ffmpeg_decode(name, hevc, Some(&filter), "rgb24");
		assert_eq!(theirs.len(), ours.pixels.len(), "{name}: keyframe {count}: sizes differ");
		for (i, (&a, &b)) in ours.pixels.iter().zip(&theirs).enumerate() {
			let d = a.abs_diff(b);
			if d > largest {
				largest = d;
				eprintln!("{name}: keyframe {count}: {d} at ({}, {}) channel {}: {a}, ffmpeg {b}", i / 3 % ours.width as usize, i / 3 / ours.width as usize, i % 3);
			}
			total += u64::from(d);
		}
		n += theirs.len() as u64;
	});
	(largest, total as f64 / n as f64)
}

#[test]
fn stills_match_ffmpegs_colours() {
	if !have_ffmpeg() {
		return;
	}
	let dir = Scratch::new("colours");
	let cases = [
		("rgb-420", "yuv420p", ""),
		("rgb-422", "yuv422p", ""),
		("rgb-444", "yuv444p", ""),
		("rgb-gray", "gray", ""),
		("rgb-10bit", "yuv420p10le", ""),
		("rgb-full-709", "yuv420p", "-color_range pc -colorspace bt709"),
		("rgb-2020", "yuv420p10le", "-colorspace bt2020nc"),
		("rgb-gbr", "gbrp", ""),
	];
	for (name, pix, colour) in cases {
		let args: Vec<String> = ["-pix_fmt", pix, "-c:v", "libx265", "-x265-params"]
			.into_iter()
			.chain(["log-level=error:keyint=4:crf=8"])
			.chain(colour.split_whitespace())
			.map(String::from)
			.collect();
		let path = encode(&dir, name, &QUIET, &args, true).unwrap();
		// Full size (chroma scaled up), then scaled down.
		for max in [0, 90] {
			let (largest, mean) = check_colours(&dir, name, &path, max);
			eprintln!("{name} at {max}: differ by {largest} at most, {mean:.3} on average");
			// ffmpeg scales planar RGB its own way; 4:4:4 YUV checks our scaling instead.
			if !(name == "rgb-gbr" && max > 0) {
				assert!(largest <= 1, "{name} at {max}: differ by {largest}");
			}
		}
	}
}

#[test]
fn keyframes_match_ffmpegs_pixels() {
	if !have_ffmpeg() {
		return;
	}
	let dir = Scratch::new("pixels");
	for (name, args, required) in encoder_cases() {
		let Some(path) = encode_case(&dir, name, &args, required) else {
			continue;
		};
		let pictures = check_pixels(&dir, name, &path);
		assert!(pictures >= 4, "{name}: {pictures} keyframes");
		eprintln!("{name}: {pictures} keyframes match ffmpeg's");
	}
}

/// With BLACK_HEVC_VIDEO set to a video of your own: every keyframe matches ffmpeg's.
#[test]
#[ignore]
fn pixels_of_a_real_video() {
	let path = std::env::var_os("BLACK_HEVC_VIDEO").expect("set BLACK_HEVC_VIDEO to a video's path");
	let n = check_pixels(&Scratch::new("real-pixels"), "the video", Path::new(&path));
	eprintln!("{n} keyframes match");
}

/// With BLACK_HEVC_VIDEO set to a video of your own: its stills are close to ffmpeg's.
#[test]
#[ignore]
fn stills_of_a_real_video() {
	let path = std::env::var_os("BLACK_HEVC_VIDEO").expect("set BLACK_HEVC_VIDEO to a video's path");
	let dir = Scratch::new("real-stills");
	for max in [0, 320] {
		let (largest, mean) = check_colours(&dir, "the video", Path::new(&path), max);
		eprintln!("at {max}: differ by {largest} at most, {mean:.3} on average");
		assert!(largest <= 1, "at {max}: differ by {largest}");
	}
}

/// The C interface's PNG, in memory and as a file, holds the same pixels as `still::rgb`.
#[test]
#[expect(unsafe_code, reason = "calls the C interface as a C caller would")]
fn c_interface_gives_the_still() {
	use black_hevc::ffi::{OK, black_hevc_free, black_hevc_still, black_hevc_still_file};
	use std::ffi::CString;
	if !have_ffmpeg() {
		return;
	}
	let dir = Scratch::new("c-interface");
	let args: Vec<String> = ["-c:v", "libx265", "-x265-params", "log-level=error:keyint=12"].map(String::from).into();
	let path = encode(&dir, "c-interface", &QUIET, &args, true).unwrap();
	let video = CString::new(path.to_str().unwrap()).unwrap();
	let (mut png, mut len) = (std::ptr::null_mut(), 0);
	let code = unsafe { black_hevc_still(video.as_ptr(), 0.6, 90, &mut png, &mut len, std::ptr::null_mut(), 0) };
	assert_eq!(code, OK);
	let bytes = unsafe { std::slice::from_raw_parts(png, len) }.to_vec();
	unsafe { black_hevc_free(png, len) };
	let out = dir.file("still.png");
	let out_c = CString::new(out.to_str().unwrap()).unwrap();
	let code = unsafe { black_hevc_still_file(video.as_ptr(), 0.6, 90, out_c.as_ptr(), std::ptr::null_mut(), 0) };
	assert_eq!(code, OK);
	assert_eq!(std::fs::read(&out).unwrap(), bytes);

	// The keyframe at or before 0.6 s: with one every 12 frames at 24 a second, the second.
	let mut file = File::open(&path).unwrap();
	let mp4 = Video::read(&mut file).unwrap();
	let key = mp4.keyframe_at(0.6).unwrap();
	assert!(key.time > 0);
	let config = mp4.hevc().unwrap();
	let mut params = ParamSets::new();
	for nal in &config.nal_units {
		params.add(nal).unwrap();
	}
	let data = key.read(&mut file).unwrap();
	let pic = picture::decode(&mut params, &nal_units(&data, config.length_size).unwrap()).unwrap();
	let rgb = still::rgb(&pic, 90);
	let image = black_png::decode(&bytes, 1 << 20).unwrap();
	assert_eq!((image.width, image.height), (rgb.width, rgb.height));
	assert_eq!(image.pixels, rgb.pixels);
}

/// Damaged keyframes (flipped bits, overwritten runs of bytes, cut-off NAL units, in the
/// parameter sets as well as the slices) decode to a picture or an error: never a panic, and
/// never slowly. Run it in a debug build too, where arithmetic overflow panics.
#[test]
fn damaged_keyframes_never_panic() {
	if !have_ffmpeg() {
		return;
	}
	let dir = Scratch::new("damage");
	const TRIALS: usize = 400;
	let mut state = 0x9E37_79B9_7F4A_7C15_u64;
	let mut random = move |below: usize| {
		state ^= state << 13;
		state ^= state >> 7;
		state ^= state << 17;
		(state % below.max(1) as u64) as usize
	};
	let cases = ["x265", "slices", "small-blocks", "quant-groups", "cu-lossless", "scaling-lists", "422", "gray", "444-10bit"];
	let mut panics = Vec::new();
	let mut decoded = 0;
	for (name, args, _) in encoder_cases().into_iter().filter(|c| cases.contains(&c.0)) {
		let path = encode_case(&dir, name, &args, true).unwrap();
		let mut file = File::open(&path).unwrap();
		let video = Video::read(&mut file).unwrap();
		let config = video.hevc().unwrap();
		for key in video.samples().iter().filter(|s| s.keyframe).take(2) {
			let data = key.read(&mut file).unwrap();
			let units = nal_units(&data, config.length_size).unwrap();
			let nals: Vec<Vec<u8>> = config.nal_units.iter().cloned().chain(units.iter().map(|n| n.to_vec())).collect();
			for trial in 0..TRIALS {
				let mut damaged = nals.clone();
				let nal = &mut damaged[random(nals.len())];
				let how = random(3);
				match how {
					0 => {
						for _ in 0..1 + random(4) {
							let at = random(nal.len());
							nal[at] ^= 1 << random(8);
						}
					}
					1 => {
						let at = random(nal.len());
						let end = (at + 1 + random(16)).min(nal.len());
						for b in &mut nal[at..end] {
							*b = random(256) as u8;
						}
					}
					_ => nal.truncate(random(nal.len())),
				}
				let refs: Vec<&[u8]> = damaged.iter().map(Vec::as_slice).collect();
				let start = std::time::Instant::now();
				let result = std::panic::catch_unwind(|| {
					if let Ok(pic) = picture::decode(&mut ParamSets::new(), &refs) {
						still::rgb(&pic, 90);
						true
					} else {
						false
					}
				});
				match result {
					Ok(true) => decoded += 1,
					Ok(false) => {}
					Err(e) => panics.push(format!(
						"{name}, keyframe at {}, trial {trial} (damage {how}): {}",
						key.time,
						e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default()
					)),
				}
				let took = start.elapsed();
				assert!(took.as_secs() < 5, "{name}, trial {trial}: took {took:?}");
			}
		}
	}
	eprintln!("{decoded} of {} damaged keyframes still decoded; {} panicked", cases.len() * 2 * TRIALS, panics.len());
	assert!(panics.is_empty(), "{}", panics.join("\n"));
}
