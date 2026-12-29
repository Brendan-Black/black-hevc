//! Writing a file whole or not at all: the new contents go to a temporary file beside the old
//! file, which is moved over it once they're on the disk.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicU64, Ordering};

/// How many symbolic links to follow, one leading to the next; Linux follows as many.
const MAX_LINKS: usize = 40;

/// How many names to try for the temporary file, when files left by killed processes have them.
const MAX_NAMES: usize = 1000;

/// Put `bytes` in the file at `out`, new or replaced. On failure the old file is as it was, and
/// no temporary file is left.
///
/// - A symbolic link stays, and the file it leads to is replaced, or made.
/// - An old file that can't be written to is refused. One that can keeps its permissions, and
///   its owner and group where the system lets this process give them. Its other hard links
///   keep the old contents.
/// - A pipe or a device is written to directly, and so is an open file named through `/proc`,
///   as `/dev/stdout` is: whoever has it open must see the bytes.
/// - A directory that takes no new file is an error, even if the old file could be written to:
///   writing over it could lose it.
pub(crate) fn replace(out: &Path, bytes: &[u8]) -> io::Result<()> {
	replace_with(out, |file| file.write_all(bytes))
}

/// [`replace`], with the contents written by `write`, which a test can make fail.
fn replace_with(out: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
	if is_device_name(out) {
		return write(&mut File::create(out)?);
	}
	// Opened by the caller's name, so the system applies all its checks, and without emptying it.
	let old = match OpenOptions::new().write(true).open(out) {
		Ok(mut file) => match file.metadata() {
			Ok(old) if old.is_file() => Some(old),
			// Through this handle: opening a pipe a second time could end it for its reader.
			Ok(_) => return write(&mut file),
			// Windows has no metadata for devices such as NUL.
			Err(_) if cfg!(windows) => return write(&mut File::create(out)?),
			Err(e) => return Err(e),
		},
		Err(e) if e.kind() == ErrorKind::NotFound => None,
		Err(e) => return Err(e),
	};
	let Some(target) = follow_links(out)? else {
		return write(&mut File::create(out)?);
	};
	let dir = directory(&target);
	let (temporary, file) = create_temporary(dir, old.is_some()).map_err(|e| match old {
		// The old file could be written to, so a bare "permission denied" would mislead.
		Some(_) => io::Error::new(e.kind(), format!("no temporary file can be made in its directory: {e}")),
		None => e,
	})?;
	if let Err(e) = fill(file, old.as_ref(), write).and_then(|()| fs::rename(&temporary, &target)) {
		return Err(match fs::remove_file(&temporary) {
			Ok(()) => e,
			Err(left) => io::Error::new(e.kind(), format!("{e} (and {} is left behind: {left})", temporary.display())),
		});
	}
	flush_directory(dir);
	Ok(())
}

/// Whether `path` is in Windows' device namespace, such as `\\.\pipe\name`.
fn is_device_name(path: &Path) -> bool {
	matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::DeviceNS(_)))
}

/// The directory that holds `path`.
fn directory(path: &Path) -> &Path {
	path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

/// Where the symbolic links at `path` lead, whether or not a file is there. None for a link in
/// `/proc`, which stands for a file someone has open and not for a name.
fn follow_links(path: &Path) -> io::Result<Option<PathBuf>> {
	let mut path = path.to_path_buf();
	for _ in 0..MAX_LINKS {
		match fs::symlink_metadata(&path) {
			Ok(found) if found.is_symlink() => {}
			Ok(_) => return Ok(Some(path)),
			Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Some(path)),
			Err(e) => return Err(e),
		}
		// The real directory, so that a `..` in the link means what the system takes it to mean.
		let dir = fs::canonicalize(directory(&path))?;
		if cfg!(target_os = "linux") && dir.starts_with("/proc") {
			return Ok(None);
		}
		path = dir.join(fs::read_link(&path)?);
	}
	Err(io::Error::other("too many symbolic links"))
}

/// Make a new file in `dir`, under a name no other thread or process has. A `private` one only
/// its owner can open, until it's given its permissions.
fn create_temporary(dir: &Path, private: bool) -> io::Result<(PathBuf, File)> {
	static NEXT: AtomicU64 = AtomicU64::new(0);
	let mut options = OpenOptions::new();
	options.write(true).create_new(true);
	#[cfg(unix)]
	if private {
		std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
	}
	#[cfg(not(unix))]
	let _ = private;
	let mut tries = 0;
	loop {
		let path = dir.join(format!(".black-hevc-{}-{}.tmp", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
		tries += 1;
		match options.open(&path) {
			Ok(file) => return Ok((path, file)),
			// Left by a killed process that had this one's number, or in use on another machine.
			Err(e) if e.kind() == ErrorKind::AlreadyExists && tries < MAX_NAMES => {}
			Err(e) => return Err(e),
		}
	}
}

/// Make `file` ready to take the old file's place, and close it.
fn fill(mut file: File, old: Option<&Metadata>, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
	if let Some(old) = old {
		keep_access(&file, old)?;
	}
	write(&mut file)?;
	file.sync_all()
}

/// Give `file` the old file's owner, group and permissions.
#[cfg(unix)]
fn keep_access(file: &File, old: &Metadata) -> io::Result<()> {
	use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown};
	let new = file.metadata()?;
	if (new.uid(), new.gid()) != (old.uid(), old.gid()) && fchown(file, Some(old.uid()), Some(old.gid())).is_err() {
		#[expect(clippy::let_underscore_must_use, reason = "only root may give files away; the file is then this process's, as a new one would be")]
		let _ = fchown(file, None, Some(old.gid()));
	}
	// After fchown, which may clear some. Never set-user-ID and the like: writing clears those.
	file.set_permissions(fs::Permissions::from_mode(old.mode() & 0o777))
}

/// Windows gives a new file its directory's access list, and a read-only file was refused.
#[cfg(not(unix))]
fn keep_access(_file: &File, _old: &Metadata) -> io::Result<()> {
	Ok(())
}

/// Put the move itself on the disk, where the system can.
#[cfg(unix)]
fn flush_directory(dir: &Path) {
	#[expect(clippy::let_underscore_must_use, reason = "the new file is whole and in place; unflushed, a power cut may bring back the old one, also whole")]
	let _ = File::open(dir).and_then(|dir| dir.sync_all());
}

/// Windows has no flush for directories.
#[cfg(not(unix))]
fn flush_directory(_dir: &Path) {}

#[cfg(test)]
mod tests {
	use super::*;

	/// A new directory, removed at the end of the test.
	struct Scratch(PathBuf);

	impl Scratch {
		fn new(name: &str) -> Scratch {
			let dir = std::env::temp_dir().join(format!("black-hevc-replace-{}-{name}", std::process::id()));
			fs::create_dir(&dir).unwrap();
			Scratch(dir)
		}

		fn names(&self) -> Vec<String> {
			let mut names: Vec<String> = fs::read_dir(&self.0).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
			names.sort();
			names
		}
	}

	impl Drop for Scratch {
		fn drop(&mut self) {
			#[expect(clippy::let_underscore_must_use, reason = "best-effort cleanup of a temporary folder")]
			let _ = fs::remove_dir_all(&self.0);
		}
	}

	/// Writes half a file, then finds the disk full.
	fn disk_full(file: &mut File) -> io::Result<()> {
		file.write_all(b"half a n")?;
		Err(ErrorKind::StorageFull.into())
	}

	#[test]
	fn a_failed_write_leaves_the_old_file_and_nothing_else() {
		let dir = Scratch::new("failed-write");
		let out = dir.0.join("still.png");
		fs::write(&out, b"the old still").unwrap();
		let e = replace_with(&out, disk_full).unwrap_err();
		assert_eq!(e.kind(), ErrorKind::StorageFull);
		assert_eq!(fs::read(&out).unwrap(), b"the old still");
		assert_eq!(dir.names(), ["still.png"]);
	}

	#[test]
	fn a_failed_write_of_a_new_file_leaves_nothing() {
		let dir = Scratch::new("failed-new");
		assert_eq!(replace_with(&dir.0.join("still.png"), disk_full).unwrap_err().kind(), ErrorKind::StorageFull);
		assert!(dir.names().is_empty());
	}

	#[test]
	fn a_failed_move_leaves_nothing() {
		let dir = Scratch::new("failed-move");
		let out = dir.0.join("still.png");
		// A directory takes the name while the still is being written.
		replace_with(&out, |file| {
			fs::create_dir(&out)?;
			file.write_all(b"a still")
		})
		.unwrap_err();
		assert!(out.is_dir());
		assert_eq!(dir.names(), ["still.png"]);
	}

	#[test]
	fn a_file_is_made_and_then_replaced() {
		let dir = Scratch::new("made");
		let out = dir.0.join("still.png");
		replace(&out, b"a long first still").unwrap();
		assert_eq!(fs::read(&out).unwrap(), b"a long first still");
		replace(&out, b"a second").unwrap();
		assert_eq!(fs::read(&out).unwrap(), b"a second");
		assert_eq!(dir.names(), ["still.png"]);
	}

	#[test]
	fn a_name_left_by_a_killed_process_is_passed_over() {
		let dir = Scratch::new("left");
		let (first, _) = create_temporary(&dir.0, false).unwrap();
		let number: u64 = first.to_str().unwrap().rsplit(['-', '.']).nth(1).unwrap().parse().unwrap();
		// Other tests take numbers too, so take the next few.
		for n in number + 1..number + 50 {
			fs::write(dir.0.join(format!(".black-hevc-{}-{n}.tmp", std::process::id())), b"left").unwrap();
		}
		replace(&dir.0.join("still.png"), b"a still").unwrap();
		assert_eq!(fs::read(dir.0.join("still.png")).unwrap(), b"a still");
		assert_eq!(dir.names().len(), 51, "the files left are still there");
	}

	#[test]
	fn a_missing_directory_is_not_found() {
		let dir = Scratch::new("missing");
		assert_eq!(replace(&dir.0.join("none/still.png"), b"a still").unwrap_err().kind(), ErrorKind::NotFound);
	}

	#[test]
	#[expect(clippy::permissions_set_readonly_false, reason = "a file about to be deleted")]
	fn a_read_only_file_is_refused() {
		let dir = Scratch::new("read-only");
		let out = dir.0.join("still.png");
		fs::write(&out, b"the old still").unwrap();
		let mut permissions = fs::metadata(&out).unwrap().permissions();
		permissions.set_readonly(true);
		fs::set_permissions(&out, permissions.clone()).unwrap();
		// Root may write to it all the same, as it always could.
		let refused = OpenOptions::new().write(true).open(&out).is_err();
		let result = replace(&out, b"a new still");
		if refused {
			assert_eq!(result.unwrap_err().kind(), ErrorKind::PermissionDenied);
			assert_eq!(fs::read(&out).unwrap(), b"the old still");
		}
		assert_eq!(dir.names(), ["still.png"]);
		// Windows can't delete it otherwise.
		permissions.set_readonly(false);
		fs::set_permissions(&out, permissions).unwrap();
	}

	#[test]
	fn two_threads_leave_one_whole_file() {
		let dir = Scratch::new("threads");
		let out = dir.0.join("still.png");
		let stills = [vec![1u8; 100_000], vec![2u8; 70_000]];
		let start = std::sync::Barrier::new(stills.len());
		std::thread::scope(|scope| {
			for still in &stills {
				scope.spawn(|| {
					start.wait();
					for _ in 0..50 {
						replace(&out, still).unwrap();
						assert!(stills.contains(&fs::read(&out).unwrap()), "a mixed or cut file");
					}
				});
			}
		});
		assert_eq!(dir.names(), ["still.png"]);
	}

	#[test]
	fn a_device_is_written_to_directly() {
		let device = if cfg!(windows) { "NUL" } else { "/dev/null" };
		replace(Path::new(device), b"a still").unwrap();
		#[cfg(unix)]
		assert!(std::os::unix::fs::FileTypeExt::is_char_device(&fs::metadata(device).unwrap().file_type()));
	}

	/// Many Windows programs open files this way, Java among them.
	#[cfg(windows)]
	#[test]
	fn a_file_held_open_is_an_error_and_stays() {
		use std::os::windows::fs::OpenOptionsExt;
		const SHARE_READ_AND_WRITE: u32 = 3;
		let dir = Scratch::new("held");
		let out = dir.0.join("still.png");
		fs::write(&out, b"the old still").unwrap();
		let held = OpenOptions::new().read(true).share_mode(SHARE_READ_AND_WRITE).open(&out).unwrap();
		assert_eq!(replace(&out, b"a new still").unwrap_err().kind(), ErrorKind::PermissionDenied);
		assert_eq!(fs::read(&out).unwrap(), b"the old still");
		assert_eq!(dir.names(), ["still.png"]);
		drop(held);
		replace(&out, b"a new still").unwrap();
	}

	#[cfg(unix)]
	mod unix {
		use super::*;
		use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt, symlink};

		#[test]
		fn a_link_stays_and_its_file_is_replaced() {
			let dir = Scratch::new("link");
			fs::create_dir_all(dir.0.join("real/deep")).unwrap();
			fs::write(dir.0.join("real/still.png"), b"the old still").unwrap();
			// Through a linked directory, where `..` is real and not the scratch directory.
			symlink("real/deep", dir.0.join("linked")).unwrap();
			symlink("../still.png", dir.0.join("real/deep/link.png")).unwrap();
			let out = dir.0.join("linked/link.png");
			replace(&out, b"a new still").unwrap();
			assert!(fs::symlink_metadata(&out).unwrap().is_symlink());
			assert_eq!(fs::read(dir.0.join("real/still.png")).unwrap(), b"a new still");
			assert_eq!(dir.names(), ["linked", "real"]);
		}

		#[test]
		fn a_dangling_link_has_its_file_made() {
			let dir = Scratch::new("dangling");
			let out = dir.0.join("link.png");
			symlink("still.png", &out).unwrap();
			replace(&out, b"a still").unwrap();
			assert_eq!(fs::read_link(&out).unwrap(), Path::new("still.png"));
			assert_eq!(fs::read(dir.0.join("still.png")).unwrap(), b"a still");
			assert_eq!(dir.names(), ["link.png", "still.png"]);
		}

		#[test]
		fn permissions_are_kept_and_new_files_get_the_usual_ones() {
			let dir = Scratch::new("permissions");
			let out = dir.0.join("still.png");
			for mode in [0o600, 0o666, 0o751] {
				fs::write(&out, b"the old still").unwrap();
				fs::set_permissions(&out, fs::Permissions::from_mode(mode)).unwrap();
				replace_with(&out, |file| {
					assert_eq!(file.metadata()?.mode() & 0o777, mode, "before anything is in it");
					file.write_all(b"a new still")
				})
				.unwrap();
				assert_eq!(fs::metadata(&out).unwrap().mode() & 0o7777, mode);
			}
			let (new, usual) = (dir.0.join("new.png"), dir.0.join("usual"));
			replace(&new, b"a still").unwrap();
			fs::write(&usual, b"").unwrap();
			assert_eq!(fs::metadata(&new).unwrap().mode(), fs::metadata(&usual).unwrap().mode());
		}

		#[test]
		fn a_directory_that_takes_no_file_is_an_error() {
			let dir = Scratch::new("closed");
			let closed = dir.0.join("closed");
			fs::create_dir(&closed).unwrap();
			let out = closed.join("still.png");
			fs::write(&out, b"the old still").unwrap();
			fs::set_permissions(&closed, fs::Permissions::from_mode(0o555)).unwrap();
			// Root may make files in it all the same.
			let refused = File::create_new(closed.join("probe")).is_err();
			let result = replace(&out, b"a new still");
			fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
			if refused {
				let e = result.unwrap_err();
				assert_eq!(e.kind(), ErrorKind::PermissionDenied);
				assert!(e.to_string().starts_with("no temporary file can be made in its directory: "), "{e}");
				assert_eq!(fs::read(&out).unwrap(), b"the old still");
			}
		}

		#[test]
		fn a_pipe_is_written_to_directly() {
			let dir = Scratch::new("pipe");
			let out = dir.0.join("pipe");
			assert!(std::process::Command::new("mkfifo").arg(&out).status().unwrap().success());
			let read = std::thread::scope(|scope| {
				let reader = scope.spawn(|| fs::read(&out).unwrap());
				replace(&out, b"a still").unwrap();
				reader.join().unwrap()
			});
			assert_eq!(read, b"a still");
			assert!(fs::metadata(&out).unwrap().file_type().is_fifo());
			assert_eq!(dir.names(), ["pipe"]);
		}

		/// As when a shell sends /dev/stdout to a file.
		#[cfg(target_os = "linux")]
		#[test]
		fn an_open_file_is_written_to_directly() {
			use std::io::Read;
			use std::os::fd::AsRawFd;
			let dir = Scratch::new("open-file");
			let path = dir.0.join("still.png");
			fs::write(&path, b"what was there before").unwrap();
			let mut open = File::open(&path).unwrap();
			replace(Path::new(&format!("/proc/self/fd/{}", open.as_raw_fd())), b"a still").unwrap();
			let mut seen = Vec::new();
			open.read_to_end(&mut seen).unwrap();
			assert_eq!(seen, b"a still");
			assert_eq!(dir.names(), ["still.png"]);
		}
	}
}
