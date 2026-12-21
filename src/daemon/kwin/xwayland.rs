//! The scale KWin applies to Xwayland.
//!
//! On a scaled session KWin runs Xwayland at the highest output scale, unless "Legacy
//! applications: scaled by the system" is chosen in the display settings
//! (`Workspace::updateXwaylandScale`, KWin 6.8.4). Scripts can read the output scales but
//! not that setting.

use std::path::PathBuf;

/// Xwayland pixels per logical pixel, given the highest output scale.
pub(super) fn scale(max_output_scale: f64) -> f64 {
    if max_output_scale.is_finite() && max_output_scale > 0.0 && clients_scale() {
        max_output_scale
    } else {
        1.0
    }
}

/// `XwaylandClientsScale` from `kdeglobals`: the user's file, then the system ones. On by
/// default.
fn clients_scale() -> bool {
    let user = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".config")));
    let system = std::env::var_os("XDG_CONFIG_DIRS").unwrap_or_else(|| "/etc/xdg".into());
    user.into_iter()
        .chain(std::env::split_paths(&system))
        .filter_map(|dir| std::fs::read_to_string(dir.join("kdeglobals")).ok())
        .find_map(|text| parse_clients_scale(&text))
        .unwrap_or(true)
}

fn parse_clients_scale(kdeglobals: &str) -> Option<bool> {
    let mut in_group = false;
    let mut value = None;
    for line in kdeglobals.lines().map(str::trim) {
        if line.starts_with('[') {
            in_group = line == "[KScreen]";
        } else if in_group
            && let Some((key, text)) = line.split_once('=')
            && key.trim() == "XwaylandClientsScale"
        {
            // KConfig's spellings of true.
            value = Some(matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "true" | "on" | "yes" | "1"
            ));
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clients_scale_is_read_from_its_group_only() {
        assert_eq!(parse_clients_scale(""), None);
        assert_eq!(
            parse_clients_scale("[General]\nXwaylandClientsScale=false\n[KScreen]\nScaleFactor=1"),
            None
        );
        assert_eq!(
            parse_clients_scale("[KScreen]\nXwaylandClientsScale=false\n[KDE]\nx=1"),
            Some(false)
        );
        assert_eq!(
            parse_clients_scale("[KScreen]\nXwaylandClientsScale=true"),
            Some(true)
        );
    }

    #[test]
    fn unusable_output_scales_mean_unscaled() {
        assert_eq!(scale(0.0), 1.0);
        assert_eq!(scale(f64::NAN), 1.0);
    }
}
