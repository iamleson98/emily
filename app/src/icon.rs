//! Menu-bar icons drawn in code: anti-aliased RGBA buffers, no asset files.
//!
//! Each state has its own colour *and* shape so the state is readable without colour vision:
//! a small dot (idle), a large dot (listening), a dot in a ring (busy), a bigger dot in a ring
//! (speaking) and a grey disc with an exclamation mark (error).

use emily_core::AssistantState;

/// Edge length of the generated icons in pixels. macOS scales menu-bar icons to about 18 points,
/// so 44 px is crisp on Retina displays.
pub const ICON_SIZE: u32 = 44;
/// Samples per axis used for anti-aliasing.
const SUPERSAMPLE: u32 = 4;

/// Which picture to draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconKind {
    /// Waiting: a small black dot, drawn as a macOS template image.
    Idle,
    /// Recording: a red dot.
    Listening,
    /// Transcribing or thinking: an amber dot in a ring.
    Busy,
    /// Speaking: a green dot in a ring.
    Speaking,
    /// Something is wrong: a grey disc with an exclamation mark.
    Error,
    /// Emily is switched off: an empty ring, drawn as a template image.
    Off,
}

impl IconKind {
    /// The idle and off icons are template images (the system tints them for light/dark menu
    /// bars).
    pub fn is_template(self) -> bool {
        matches!(self, Self::Idle | Self::Off)
    }

    fn color(self) -> [u8; 3] {
        match self {
            Self::Idle | Self::Off => [0, 0, 0],
            Self::Listening => [235, 64, 52],
            Self::Busy => [245, 166, 35],
            Self::Speaking => [52, 199, 89],
            Self::Error => [142, 142, 147],
        }
    }
}

/// The icon for an assistant state.
pub fn kind_for(state: &AssistantState) -> IconKind {
    match state {
        AssistantState::Idle => IconKind::Idle,
        AssistantState::Listening => IconKind::Listening,
        AssistantState::Transcribing | AssistantState::Thinking { .. } => IconKind::Busy,
        AssistantState::Speaking => IconKind::Speaking,
        AssistantState::Error(_) => IconKind::Error,
    }
}

fn dist(x: f32, y: f32, cx: f32, cy: f32) -> f32 {
    (x - cx).hypot(y - cy)
}

/// Is the point `(x, y)` (in 0..1 icon coordinates) painted?
fn painted(kind: IconKind, x: f32, y: f32) -> bool {
    let d = dist(x, y, 0.5, 0.5);
    match kind {
        IconKind::Idle => d <= 0.24,
        IconKind::Off => (0.27..=0.38).contains(&d),
        IconKind::Listening => d <= 0.38,
        IconKind::Busy => d <= 0.20 || (0.30..=0.40).contains(&d),
        IconKind::Speaking => d <= 0.25 || (0.34..=0.44).contains(&d),
        IconKind::Error => {
            let bar = (0.46..=0.54).contains(&x) && (0.24..=0.58).contains(&y);
            let dot = dist(x, y, 0.5, 0.71) <= 0.06;
            d <= 0.40 && !bar && !dot
        }
    }
}

/// Render `kind` as a straight-alpha RGBA buffer of `size` x `size` pixels.
pub fn render(kind: IconKind, size: u32) -> Vec<u8> {
    let [r, g, b] = kind.color();
    let n = SUPERSAMPLE;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for py in 0..size {
        for px in 0..size {
            let mut inside = 0u32;
            for sy in 0..n {
                for sx in 0..n {
                    let x = (px as f32 + (sx as f32 + 0.5) / n as f32) / size as f32;
                    let y = (py as f32 + (sy as f32 + 0.5) / n as f32) / size as f32;
                    inside += u32::from(painted(kind, x, y));
                }
            }
            let alpha = (inside * 255 + n * n / 2) / (n * n);
            out.extend_from_slice(&[r, g, b, alpha as u8]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(buf: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * size + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    }

    const ALL: [IconKind; 6] = [
        IconKind::Idle,
        IconKind::Listening,
        IconKind::Busy,
        IconKind::Speaking,
        IconKind::Error,
        IconKind::Off,
    ];

    #[test]
    fn buffers_have_the_right_size() {
        for kind in ALL {
            assert_eq!(
                render(kind, ICON_SIZE).len(),
                (ICON_SIZE * ICON_SIZE * 4) as usize
            );
            assert_eq!(render(kind, 22).len(), 22 * 22 * 4);
        }
    }

    #[test]
    fn corners_are_transparent_and_centres_are_painted() {
        let s = ICON_SIZE;
        for kind in ALL {
            let buf = render(kind, s);
            assert_eq!(pixel(&buf, s, 0, 0)[3], 0, "{kind:?}");
            assert_eq!(pixel(&buf, s, s - 1, s - 1)[3], 0, "{kind:?}");
        }
        for kind in [
            IconKind::Idle,
            IconKind::Listening,
            IconKind::Busy,
            IconKind::Speaking,
        ] {
            assert_eq!(pixel(&render(kind, s), s, s / 2, s / 2)[3], 255, "{kind:?}");
        }
    }

    #[test]
    fn colours_match_the_state() {
        let s = ICON_SIZE;
        let centre = |k| pixel(&render(k, s), s, s / 2, s / 2);
        assert_eq!(&centre(IconKind::Idle)[..3], &[0, 0, 0]);
        let red = centre(IconKind::Listening);
        assert!(red[0] > 200 && red[1] < 100 && red[2] < 100);
        let green = centre(IconKind::Speaking);
        assert!(green[1] > green[0] && green[1] > green[2]);
        let amber = centre(IconKind::Busy);
        assert!(amber[0] > 200 && amber[1] > 120 && amber[2] < 80);
    }

    #[test]
    fn error_icon_has_an_exclamation_mark_cutout() {
        let s = ICON_SIZE;
        let buf = render(IconKind::Error, s);
        // The bar of the "!" is transparent, the disc beside it is not.
        assert_eq!(pixel(&buf, s, s / 2, (s as f32 * 0.4) as u32)[3], 0);
        assert_eq!(pixel(&buf, s, (s as f32 * 0.3) as u32, s / 2)[3], 255);
    }

    #[test]
    fn edges_are_anti_aliased() {
        let s = ICON_SIZE;
        let buf = render(IconKind::Listening, s);
        let partial = buf
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 0 && p[3] < 255)
            .count();
        assert!(
            partial > 20,
            "expected smooth edges, got {partial} partial pixels"
        );
    }

    #[test]
    fn every_state_has_a_distinct_picture() {
        let s = ICON_SIZE;
        let pics: Vec<Vec<u8>> = ALL.iter().map(|k| render(*k, s)).collect();
        for i in 0..pics.len() {
            for j in i + 1..pics.len() {
                assert_ne!(pics[i], pics[j], "{:?} vs {:?}", ALL[i], ALL[j]);
            }
        }
    }

    #[test]
    fn state_mapping_and_template_flag() {
        assert_eq!(kind_for(&AssistantState::Idle), IconKind::Idle);
        assert_eq!(kind_for(&AssistantState::Listening), IconKind::Listening);
        assert_eq!(kind_for(&AssistantState::Transcribing), IconKind::Busy);
        assert_eq!(
            kind_for(&AssistantState::Thinking {
                tool: Some("x".into())
            }),
            IconKind::Busy
        );
        assert_eq!(kind_for(&AssistantState::Speaking), IconKind::Speaking);
        assert_eq!(
            kind_for(&AssistantState::Error("e".into())),
            IconKind::Error
        );
        assert!(IconKind::Idle.is_template());
        assert!(IconKind::Off.is_template());
        assert!(!IconKind::Listening.is_template());
    }
}
