//! Programs that end together with everything they have started.

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    TerminateJobObject,
};

use crate::system::Handle;

/// A job object of Windows.
pub struct Group(Handle);

impl Group {
    /// With `bound` the programs also end when the group is dropped or the helper ends.
    pub fn new(bound: bool) -> windows::core::Result<Self> {
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // Some installers and browsers insist on starting programs outside of any job.
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        if bound {
            limits.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        }
        // SAFETY: the pointer belongs to a local variable of the size that is passed.
        unsafe {
            let group = Self(Handle(CreateJobObjectW(None, None)?));
            SetInformationJobObject(
                group.0.0,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            )?;
            Ok(group)
        }
    }

    /// The process and all that it starts from now on.
    pub fn add(&self, process: HANDLE) {
        // SAFETY: both handles are open. It fails if the process has already ended.
        let _ = unsafe { AssignProcessToJobObject(self.0.0, process) };
    }

    pub fn end(&self) {
        // SAFETY: the handle is open as long as the group exists.
        let _ = unsafe { TerminateJobObject(self.0.0, 1) };
    }
}
