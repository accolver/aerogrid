#![forbid(unsafe_code)]

//! Shared `#![forbid(unsafe_code)]` Linux desktop utilities shared between
//! `aero-backend-linux-x11` and `aero-backend-linux-wayland` (`TDD.md §2, §8.2, §8.3, §11`).
//!
//! Contains:
//! - Zero-FFI `PipeWire` (`wpctl`) + `PulseAudio` (`pactl`) volume control with bounded serial worker
//! - `systemd --user` login-item unit rendering, escaping, validation, and non-`--now` control
//! - Safe `rustix::fs` `0700`/`0600` `O_NOFOLLOW` private socket/script/file helpers on Linux

pub mod fs_sec;
pub mod systemd;
pub mod volume;

pub use systemd::{
    SYSTEMD_UNIT_NAME, escape_systemd_exec_arg, render_systemd_user_unit,
    set_login_item_systemd_blocking, validate_systemd_unit_text,
};
pub use volume::{
    CommandOutput, CommandRunner, LinuxAuxWorker, MAX_AUX_BACKLOG, OsCommandRunner,
    VOLUME_CMD_TIMEOUT, VolumeEventSink, compute_pactl_target_percent,
    execute_volume_op_with_runner, parse_pactl_mute, parse_pactl_volume_percent,
    parse_wpctl_get_volume, wpctl_args_for_op,
};
