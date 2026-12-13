//! A Windows Job Object that ends child processes (Piper) together with WikiHelp.
//!
//! `kill_on_drop` only helps when Rust drops the child. Quitting through `std::process::exit`
//! (Tauri's `app.exit`) or a crash skips that, and Piper would go on synthesizing on several
//! cores. Children assigned to [`children`] are in a job created with
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`; the job's only handle is never closed by WikiHelp, so
//! Windows closes it when the process ends, however it ends, and kills them.

#[cfg(all(windows, test))]
pub(crate) use windows_impl::Job;
#[cfg(windows)]
pub(crate) use windows_impl::children;

#[cfg(windows)]
mod windows_impl {
    use std::os::windows::io::RawHandle;
    use std::sync::OnceLock;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    /// A job whose processes are killed when its last handle closes (on drop, or when this
    /// process ends).
    pub(crate) struct Job(HANDLE);

    // SAFETY: a job handle is a kernel object handle; Windows allows using it from any thread.
    unsafe impl Send for Job {}
    // SAFETY: as above; the handle is only read after creation.
    unsafe impl Sync for Job {}

    impl Job {
        pub(crate) fn new() -> std::io::Result<Self> {
            // SAFETY: null attributes and name create an unnamed job with default security.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let job = Self(handle);
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: `info` is a valid JOBOBJECT_EXTENDED_LIMIT_INFORMATION of the size
            // passed, for the information class that expects it.
            let ok = unsafe {
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(job)
        }

        /// Puts a running process (and the children it starts later) into the job.
        pub(crate) fn assign(&self, process: RawHandle) -> std::io::Result<()> {
            // SAFETY: both handles are valid: the job is owned by `self`, the process handle
            // belongs to a child the caller still holds.
            let ok = unsafe { AssignProcessToJobObject(self.0, process as HANDLE) };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle is owned by `self` and closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// The process-wide job for child processes, made on first use. `None` if Windows refused
    /// to create it (children then still end with `kill_on_drop`, but not on a crash).
    pub(crate) fn children() -> Option<&'static Job> {
        static JOB: OnceLock<Option<Job>> = OnceLock::new();
        JOB.get_or_init(|| match Job::new() {
            Ok(job) => Some(job),
            Err(e) => {
                eprintln!("voice: cannot create a job object for child processes: {e}");
                None
            }
        })
        .as_ref()
    }
}
