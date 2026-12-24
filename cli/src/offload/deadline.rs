//! Wait for discovery or broker I/O without adding the process's timer slack
//! to the short, shared reservation deadline.

use std::io;
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

pub(super) fn wait_readable(fd: &impl AsFd, deadline: Instant) -> io::Result<()> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match wait_once(fd, remaining) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
            Ok(()) if Instant::now() >= deadline => return Err(io::ErrorKind::TimedOut.into()),
            Ok(()) => return Ok(()),
        }
    }
}

#[cfg(target_os = "linux")]
fn wait_once(fd: &impl AsFd, remaining: Duration) -> io::Result<()> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::time::{
        Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, timerfd_create,
        timerfd_settime,
    };

    // Unlike a timed poll or futex wait, timerfd is not delayed by PR_SET_TIMERSLACK.
    let timer = timerfd_create(TimerfdClockId::Monotonic, TimerfdFlags::CLOEXEC)?;
    let spec = Itimerspec {
        it_interval: Timespec::default(),
        it_value: remaining
            .try_into()
            .map_err(|_| io::ErrorKind::InvalidInput)?,
    };
    timerfd_settime(&timer, TimerfdTimerFlags::empty(), &spec)?;
    let mut fds = [
        PollFd::new(fd, PollFlags::IN),
        PollFd::new(&timer, PollFlags::IN),
    ];
    poll(&mut fds, None)?;
    if !fds[1].revents().is_empty() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn wait_once(fd: &impl AsFd, remaining: Duration) -> io::Result<()> {
    use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};
    use std::os::fd::AsRawFd;

    // Request minimal coalescing for this one timer, not a process-wide QoS change.
    let queue = Kqueue::new()?;
    let once = EvFlags::EV_ADD | EvFlags::EV_ONESHOT;
    let read = KEvent::new(
        usize::try_from(fd.as_fd().as_raw_fd()).map_err(|_| io::ErrorKind::InvalidInput)?,
        EventFilter::EVFILT_READ,
        once,
        FilterFlag::empty(),
        0,
        0,
    );
    let timer = KEvent::new(
        0,
        EventFilter::EVFILT_TIMER,
        once,
        FilterFlag::NOTE_NSECONDS | FilterFlag::from_bits_retain(nix::libc::NOTE_CRITICAL),
        isize::try_from(remaining.as_nanos()).map_err(|_| io::ErrorKind::InvalidInput)?,
        0,
    );
    let mut events = [read];
    queue.kevent(&[read, timer], &mut events, None)?;
    let [event] = events;
    if event.flags().contains(EvFlags::EV_ERROR) {
        return Err(io::Error::from_raw_os_error(
            i32::try_from(event.data()).unwrap_or(nix::libc::EIO),
        ));
    }
    if event.filter()? == EventFilter::EVFILT_TIMER {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn wait_once(fd: &impl AsFd, remaining: Duration) -> io::Result<()> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let timeout = Timespec::try_from(remaining).map_err(|_| io::ErrorKind::InvalidInput)?;
    if poll(&mut [PollFd::new(fd, PollFlags::IN)], Some(&timeout))? == 0 {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(())
}
