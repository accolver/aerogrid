#![no_main]
#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use aero_config::{ParseOptions, TargetProfile, parse_config_str};
use aero_platform::{CoordSpace, MonitorInfo, Rect};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&selector, rest)) = data.split_first() else {
        return;
    };
    if let Ok(toml_str) = std::str::from_utf8(rest) {
        let mut inherited_env = BTreeMap::new();
        inherited_env.insert("PATH".to_owned(), "/usr/bin:/bin".to_owned());
        let active_profile = TargetProfile::ALL[usize::from(selector) % TargetProfile::ALL.len()];
        let running_tabs = match (selector >> 3) & 0b11 {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        };
        let opts = ParseOptions {
            active_profile,
            merge_defaults: selector & 0x20 != 0,
            inherited_env,
            running_experimental_native_tabs: running_tabs,
        };
        let res = parse_config_str(toml_str, &opts);
        assert_eq!(res.profiles.len(), TargetProfile::ALL.len());

        let monitors = [
            MonitorInfo {
                id: "m1".to_owned(),
                name: "Built-in Display".to_owned(),
                is_primary: true,
                rect: Rect::new(0, 0, 1440, 900),
                work_area: Rect::new(0, 25, 1440, 875),
                coord_space: CoordSpace::Logical,
                scale_factor: 2.0,
                appkit_screen_index: None,
                tiling_height_inset: 1,
            },
            MonitorInfo {
                id: "m2".to_owned(),
                name: "Dell U2723QE".to_owned(),
                is_primary: false,
                rect: Rect::new(1440, 0, 2560, 1440),
                work_area: Rect::new(1440, 0, 2560, 1440),
                coord_space: CoordSpace::Physical,
                scale_factor: 1.5,
                appkit_screen_index: None,
                tiling_height_inset: 0,
            },
        ];
        let gaps = &res.active_config().gaps;
        let _ = gaps.outer_top.resolve_for_monitor(&monitors[0], &monitors);
        let _ = gaps.outer_top.resolve_for_monitor(&monitors[1], &monitors);
    }
});
