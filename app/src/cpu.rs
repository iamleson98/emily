//! Is this processor new enough for the speech engine?
//!
//! The Windows build of whisper.cpp is made for x86-64 processors with AVX2, FMA, F16C and BMI2
//! (`GGML_*` flags in the release workflow), not for the build machine's processor. Many PCs
//! lack them: Intel processors before Haswell (2013), Pentium and Celeron models up to about
//! 2021, Atom-class chips (N4000/N5000/J series) and AMD processors before about 2015. On such a
//! PC the speech engine would stop the program with "illegal instruction" and no message, so
//! `main` asks first and explains instead.
//!
//! The check runs at the start of `main`, before any speech code. What it cannot cover: code that
//! the operating system runs while loading the program, before `main` (C++ static
//! constructors of the linked libraries). whisper.cpp's own files are not built with AVX2 (the
//! flags apply to ggml's CPU backend only), and none of ggml's CPU backend is known to run
//! before `main`, but that is not proven.
//!
//! Only Windows on x86-64 acts on it; elsewhere [`missing_here`] finds nothing.

/// The processor features the speech engine is built for, as the system reports them.
#[cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Features {
    pub avx: bool,
    pub avx2: bool,
    pub fma: bool,
    pub f16c: bool,
    pub bmi2: bool,
}

/// The names of the features in `have` that the speech engine needs but are missing.
#[cfg_attr(not(all(windows, target_arch = "x86_64")), allow(dead_code))]
pub fn missing(have: Features) -> Vec<&'static str> {
    [
        ("AVX", have.avx),
        ("AVX2", have.avx2),
        ("FMA", have.fma),
        ("F16C", have.f16c),
        ("BMI2", have.bmi2),
    ]
    .into_iter()
    .filter_map(|(name, present)| (!present).then_some(name))
    .collect()
}

/// What to tell the person when features are missing (`None`: all is well).
pub fn message(missing: &[&str]) -> Option<String> {
    if missing.is_empty() {
        return None;
    }
    Some(format!(
        "This PC's processor is too old for Emily's speech engine. It needs a processor with \
         AVX2 (most Intel Core processors from 2013 on, AMD processors from 2015 on). This one \
         lacks: {}.",
        missing.join(", ")
    ))
}

/// The missing features of this processor, where the check applies (Windows on x86-64).
pub fn missing_here() -> Vec<&'static str> {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        missing(Features {
            avx: std::is_x86_feature_detected!("avx"),
            avx2: std::is_x86_feature_detected!("avx2"),
            fma: std::is_x86_feature_detected!("fma"),
            f16c: std::is_x86_feature_detected!("f16c"),
            bmi2: std::is_x86_feature_detected!("bmi2"),
        })
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    {
        Vec::new()
    }
}

/// Tell the person that the processor is too old: on the console, and in a message box when
/// Emily has no console of someone else's to print to (started from the Start menu or at
/// login).
pub fn explain(text: &str) {
    tracing::error!("{text}");
    eprintln!("{text}");
    #[cfg(windows)]
    if crate::platform::has_own_console() {
        crate::platform::message_box("Emily", text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: Features = Features {
        avx: true,
        avx2: true,
        fma: true,
        f16c: true,
        bmi2: true,
    };

    #[test]
    fn a_modern_processor_passes() {
        assert!(missing(ALL).is_empty());
        assert_eq!(message(&missing(ALL)), None);
    }

    #[test]
    fn an_old_processor_is_told_what_it_lacks() {
        // A Sandy Bridge Core i5 (2011): AVX but no AVX2, FMA or BMI2; F16C came with Ivy Bridge.
        let sandy = Features {
            avx2: false,
            fma: false,
            f16c: false,
            bmi2: false,
            ..ALL
        };
        assert_eq!(missing(sandy), ["AVX2", "FMA", "F16C", "BMI2"]);
        // A Celeron N4020 (2019): no AVX at all.
        let celeron = Features {
            avx: false,
            avx2: false,
            fma: false,
            f16c: false,
            bmi2: false,
        };
        let text = message(&missing(celeron)).expect("a message");
        assert!(text.contains("too old"), "{text}");
        assert!(text.contains("AVX2"), "{text}");
        assert!(
            text.ends_with("lacks: AVX, AVX2, FMA, F16C, BMI2."),
            "{text}"
        );
        // One missing feature is enough.
        assert!(message(&missing(Features { bmi2: false, ..ALL })).is_some());
    }

    #[test]
    fn this_build_machine_has_what_it_needs() {
        // The CI runners and the Macs this is built on are new enough; elsewhere nothing is
        // checked.
        assert!(missing_here().is_empty(), "{:?}", missing_here());
    }
}
