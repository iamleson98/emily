//! The helper's command line.

use std::path::PathBuf;

/// Everything one print needs.
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub input: PathBuf,
    pub output: PathBuf,
    /// Paper size in points.
    pub width: f64,
    pub height: f64,
    /// Margins in points.
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
    pub left: f64,
}

const USAGE: &str = "usage: emily-pdf-helper <in.html> <out.pdf> <width_pt> <height_pt> <top> <right> <bottom> <left>";

/// Parse the arguments after the program name.
pub fn parse(args: &[String]) -> Result<Job, String> {
    if args.len() != 8 {
        return Err(USAGE.into());
    }
    let num = |i: usize, what: &str| -> Result<f64, String> {
        let v: f64 = args[i]
            .parse()
            .map_err(|_| format!("{what} is not a number: {}", args[i]))?;
        if v.is_finite() {
            Ok(v)
        } else {
            Err(format!("{what} is not a finite number"))
        }
    };
    let job = Job {
        input: PathBuf::from(&args[0]),
        output: PathBuf::from(&args[1]),
        width: num(2, "the width")?,
        height: num(3, "the height")?,
        top: num(4, "the top margin")?,
        right: num(5, "the right margin")?,
        bottom: num(6, "the bottom margin")?,
        left: num(7, "the left margin")?,
    };
    if !job.output.is_absolute() {
        return Err("the output path must be absolute".into());
    }
    // A page between 1 inch and 200 inches either way (PDF's own limit is 200 inches).
    for (v, what) in [(job.width, "width"), (job.height, "height")] {
        if !(72.0..=14400.0).contains(&v) {
            return Err(format!("the paper {what} must be 72 to 14400 points"));
        }
    }
    for (v, what) in [
        (job.top, "top"),
        (job.right, "right"),
        (job.bottom, "bottom"),
        (job.left, "left"),
    ] {
        if v < 0.0 {
            return Err(format!("the {what} margin cannot be negative"));
        }
    }
    if job.left + job.right >= job.width || job.top + job.bottom >= job.height {
        return Err("the margins leave no room on the page".into());
    }
    Ok(job)
}

// The helper only runs on macOS, and these command lines use Unix absolute paths (`/t/out.pdf`
// is not absolute on Windows).
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn a_good_command_line() {
        let j = parse(&a(&[
            "in.html",
            "/t/out.pdf",
            "595",
            "842",
            "56.7",
            "56.7",
            "56.7",
            "56.7",
        ]))
        .unwrap();
        assert_eq!(j.width, 595.0);
        assert_eq!(j.left, 56.7);
        assert_eq!(j.output, PathBuf::from("/t/out.pdf"));
    }

    #[test]
    fn bad_command_lines_are_refused() {
        assert!(parse(&a(&["in.html"])).unwrap_err().contains("usage"));
        let bad =
            |w: &str, t: &str| parse(&a(&["i", "/o", w, "842", t, "0", "0", "0"])).unwrap_err();
        assert!(
            parse(&a(&["i", "out.pdf", "595", "842", "0", "0", "0", "0"]))
                .unwrap_err()
                .contains("absolute")
        );
        assert!(bad("abc", "0").contains("not a number"));
        assert!(bad("NaN", "0").contains("finite"));
        assert!(bad("10", "0").contains("72 to 14400"));
        assert!(bad("595", "-1").contains("negative"));
        assert!(
            parse(&a(&["i", "/o", "595", "842", "0", "300", "0", "300"]))
                .unwrap_err()
                .contains("no room")
        );
    }
}
