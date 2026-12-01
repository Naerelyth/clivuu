//! File-name templates shared by configuration, preview and
//! publication. No desktop, clock, or GUI dependency is needed here.
use crate::{Result, i18n::t};
use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Media {
    Image,
    Video,
}
#[derive(Clone, Copy, Debug)]
pub struct DateParts {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub weekday: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub millisecond: u32,
}
impl DateParts {
    pub const EXAMPLE: Self = Self {
        year: 2026,
        month: 11,
        day: 5,
        weekday: 4,
        hour: 20,
        minute: 22,
        second: 56,
        millisecond: 123,
    };
}

#[derive(Clone, Debug)]
pub struct NameContext {
    pub date: DateParts,
    pub timezone: String,
    pub uuid: String,
    pub unix_seconds: i64,
    pub unix_millis: i64,
    pub os: String,
    pub computer_name: String,
    pub user_name: String,
}
impl NameContext {
    pub fn example() -> Self {
        Self {
            date: DateParts::EXAMPLE,
            timezone: "CST".into(),
            uuid: "6a8361b1-7343-42da-b5d8-24617167a0c6".into(),
            unix_seconds: 1793881376,
            unix_millis: 1793881376123,
            os: "Linux".into(),
            computer_name: "computer".into(),
            user_name: "user".into(),
        }
    }
}

fn date(format: &str, context: &NameContext) -> Result<String> {
    let time = context.date;
    let months = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let days = [
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
    ];
    let month = months[(time.month.saturating_sub(1) as usize).min(11)];
    let day = days[(time.weekday.saturating_sub(1) as usize).min(6)];
    let mut rest = format;
    let mut output = String::with_capacity(format.len() + 8);
    while !rest.is_empty() {
        if let Some(quoted) = rest.strip_prefix('\'') {
            let end = quoted
                .find('\'')
                .ok_or_else(|| t("Unclosed quote in file name template"))?;
            output.push_str(&quoted[..end]);
            rest = &quoted[end + 1..];
            continue;
        }
        if let Some(after) = rest.strip_prefix("yyyy") {
            let _ = write!(output, "{:04}", time.year);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("yy") {
            let _ = write!(output, "{:02}", time.year.rem_euclid(100));
            rest = after;
        } else if let Some(after) = rest.strip_prefix("MMMM") {
            output.push_str(month);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("MMM") {
            output.push_str(&month[..3]);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("MM") {
            let _ = write!(output, "{:02}", time.month);
            rest = after;
        } else if let Some(after) = rest.strip_prefix('M') {
            let _ = write!(output, "{}", time.month);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("dddd") {
            output.push_str(day);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("ddd") {
            output.push_str(&day[..3]);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("dd") {
            let _ = write!(output, "{:02}", time.day);
            rest = after;
        } else if let Some(after) = rest.strip_prefix('d') {
            let _ = write!(output, "{}", time.day);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("HH").or_else(|| rest.strip_prefix("hh")) {
            let _ = write!(output, "{:02}", time.hour);
            rest = after;
        } else if let Some(after) = rest.strip_prefix('H').or_else(|| rest.strip_prefix('h')) {
            let _ = write!(output, "{}", time.hour);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("mm") {
            let _ = write!(output, "{:02}", time.minute);
            rest = after;
        } else if let Some(after) = rest.strip_prefix('m') {
            let _ = write!(output, "{}", time.minute);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("ss") {
            let _ = write!(output, "{:02}", time.second);
            rest = after;
        } else if let Some(after) = rest.strip_prefix('s') {
            let _ = write!(output, "{}", time.second);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("zzz") {
            let _ = write!(output, "{:03}", time.millisecond);
            rest = after;
        } else if let Some(after) = rest.strip_prefix('z') {
            let _ = write!(output, "{}", time.millisecond);
            rest = after;
        } else if let Some(after) = rest.strip_prefix('t') {
            output.push_str(&context.timezone);
            rest = after;
        } else {
            let c = rest.chars().next().unwrap();
            if c.is_ascii_alphabetic() {
                return Err(t("Unknown date token in file name template").into());
            }
            output.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    Ok(output)
}

fn push_literal_segment(output: &mut String, segment: &str, last_literal_dot: &mut Option<usize>) {
    for c in segment.chars() {
        let pos = output.len();
        output.push(c);
        if c == '/' {
            *last_literal_dot = None;
        } else if c == '.' {
            *last_literal_dot = Some(pos);
        }
    }
}

/// `$yyyy-MM-dd_HH-mm-ss$` expands local date/time. `$$` is a literal `$`.
/// Relative subfolders are supported; absolute paths and parent traversal are rejected.
pub fn render(template: &str, context: &NameContext, media: Media) -> Result<String> {
    let mut rest = template;
    let mut output = String::with_capacity(template.len() + 16);
    let mut last_literal_dot: Option<usize> = None;
    while let Some(pos) = rest.find(['$', '%']) {
        push_literal_segment(&mut output, &rest[..pos], &mut last_literal_dot);
        let delimiter = rest.as_bytes()[pos] as char;
        rest = &rest[pos + 1..];
        if delimiter == '$' {
            let end = rest
                .find('$')
                .ok_or_else(|| t("Unclosed date expression in file name template"))?;
            match &rest[..end] {
                "" => output.push('$'),
                "uuid" => {
                    output.push_str(&context.uuid);
                    last_literal_dot = None;
                }
                "unix" => {
                    let _ = write!(output, "{}", context.unix_seconds);
                    last_literal_dot = None;
                }
                "unix_ms" => {
                    let _ = write!(output, "{}", context.unix_millis);
                    last_literal_dot = None;
                }
                format => {
                    output.push_str(&date(format, context)?);
                    last_literal_dot = None;
                }
            }
            rest = &rest[end + 1..];
        } else {
            let end = rest
                .find('%')
                .ok_or_else(|| t("Unclosed variable in file name template"))?;
            let token = &rest[..end];
            if token.is_empty() {
                output.push('%');
            } else {
                let value = match token {
                    "os" => &context.os,
                    "computername" => &context.computer_name,
                    "username" => &context.user_name,
                    _ => return Err(t("Unknown variable in file name template").into()),
                };
                output.extend(value.chars().map(|c| {
                    if c.is_control() || matches!(c, '/' | '\\') {
                        '_'
                    } else {
                        c
                    }
                }));
                last_literal_dot = None;
            }
            rest = &rest[end + 1..];
        }
    }
    push_literal_segment(&mut output, rest, &mut last_literal_dot);
    if output.is_empty()
        || output.len() > 4096
        || output.chars().any(|c| c.is_control() || c == '\\')
        || Path::new(&output)
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
        || output
            .split('/')
            .any(|part| part.is_empty() || part.len() > 240)
    {
        return Err(t("Use a relative path without '..' (up to 240 bytes per component)").into());
    }
    let path = Path::new(&output);
    let hidden_stem = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with('.'));
    if hidden_stem || output.ends_with('.') {
        extension(path, media)?;
    } else if extension(path, media).is_err() {
        let explicit_non_media_ext = last_literal_dot.is_some_and(|dot| {
            let suffix = &output[dot + 1..];
            !suffix.is_empty() && !suffix.bytes().all(|b| b.is_ascii_digit())
        });
        if explicit_non_media_ext {
            extension(path, media)?;
        } else {
            let default_ext = match media {
                Media::Image => "png",
                Media::Video => "mp4",
            };
            output = format!("{output}.{default_ext}");
        }
    }
    if Path::new(&output)
        .file_name()
        .and_then(|n| n.to_str())
        .is_none_or(|n| n.len() > 240)
    {
        return Err(t("Use a relative path without '..' (up to 240 bytes per component)").into());
    }
    Ok(output)
}

pub fn render_name(template: &str, context: &NameContext, media: Media) -> Result<String> {
    let name = render(template, context, media)?;
    if name.contains('/') {
        return Err(t("Manual save templates must contain only a file name").into());
    }
    Ok(name)
}

pub fn extension(path: &Path, media: Media) -> Result<String> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if match media {
        Media::Image => crate::image::export::Format::from_path(path).is_ok(),
        Media::Video => crate::recording::Format::from_path(path).is_some(),
    } {
        Ok(ext)
    } else {
        Err(t(match media {
            Media::Image => "Choose a PNG or JPEG file name",
            Media::Video => "Choose a WebM, MP4 or GIF file name",
        })
        .into())
    }
}

pub fn numbered(path: &Path, number: u32) -> PathBuf {
    if number == 0 {
        return path.to_owned();
    }
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) if !ext.is_empty() => path.with_file_name(format!("{stem} ({number}).{ext}")),
        _ => path.with_file_name(format!("{stem} ({number})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn templates_are_identical_for_preview_and_files_and_cannot_traverse() {
        assert_eq!(
            render(
                "Clivuu_$yyyy-MM-dd_HH-mm-ss$",
                &NameContext::example(),
                Media::Image
            )
            .unwrap(),
            "Clivuu_2026-11-05_20-22-56.png"
        );
        assert_eq!(
            render(
                "Clivuu_$yyyy-MM-dd_HH-mm-ss$",
                &NameContext::example(),
                Media::Video
            )
            .unwrap(),
            "Clivuu_2026-11-05_20-22-56.mp4"
        );
        assert_eq!(
            render(
                "Clivuu_$yyyy-MM-dd_HH-mm-ss$.png",
                &NameContext::example(),
                Media::Image
            )
            .unwrap(),
            "Clivuu_2026-11-05_20-22-56.png"
        );
        assert_eq!(
            render(
                "视频_$yy-M-d_HH-mm-ss-zzz$.webm",
                &NameContext::example(),
                Media::Video
            )
            .unwrap(),
            "视频_26-11-5_20-22-56-123.webm"
        );
        assert_eq!(
            render("$$$yyyy$.jpg", &NameContext::example(), Media::Image).unwrap(),
            "$2026.jpg"
        );
        assert_eq!(
            render(
                "$yyyy$/$MM$/Clivuu_$yyyy-MM-dd_HH-mm-ss$",
                &NameContext::example(),
                Media::Image
            )
            .unwrap(),
            "2026/11/Clivuu_2026-11-05_20-22-56.png"
        );
        for name in [
            "../$yyyy$",
            "/$yyyy$",
            "$yyyy",
            "$unknown$",
            "x.gif",
            "x.",
            ".png",
            ".hidden",
            "a\n",
        ] {
            assert!(
                render(name, &NameContext::example(), Media::Image).is_err(),
                "{name}"
            );
        }
        assert!(render("x.png", &NameContext::example(), Media::Video).is_err());
        assert_eq!(
            render(
                "$dddd_ddd_MMMM_MMM_t$_%os%_%username%_$uuid$_$unix$_$unix_ms$",
                &NameContext::example(),
                Media::Image
            )
            .unwrap(),
            "Thursday_Thu_November_Nov_CST_Linux_user_6a8361b1-7343-42da-b5d8-24617167a0c6_1793881376_1793881376123.png"
        );
        assert_eq!(
            render(
                "$yyyy$/$MM$/Clivuu_$yyyy-MM-dd_HH-mm-ss$.png",
                &NameContext::example(),
                Media::Image
            )
            .unwrap(),
            "2026/11/Clivuu_2026-11-05_20-22-56.png"
        );
        assert!(render_name("$yyyy$/x", &NameContext::example(), Media::Image).is_err());
        let mut unsafe_value = NameContext::example();
        unsafe_value.user_name = "../user\n".into();
        assert_eq!(
            render("%username%.png", &unsafe_value, Media::Image).unwrap(),
            ".._user_.png"
        );
        assert_eq!(
            numbered(Path::new("/tmp/截图.png"), 2),
            Path::new("/tmp/截图 (2).png")
        );
        assert_eq!(
            numbered(Path::new("/tmp/plain"), 2),
            Path::new("/tmp/plain (2)")
        );
        assert_eq!(
            render("Clivuu_$yyyy.MM.dd$", &NameContext::example(), Media::Image).unwrap(),
            "Clivuu_2026.11.05.png"
        );
        assert_eq!(
            render("report.2026", &NameContext::example(), Media::Image).unwrap(),
            "report.2026.png"
        );
        let mut dotted_host = NameContext::example();
        dotted_host.computer_name = "host.local".into();
        dotted_host.timezone = "%username%".into();
        dotted_host.user_name = "$yyyy$".into();
        assert_eq!(
            render("%computername%", &dotted_host, Media::Image).unwrap(),
            "host.local.png"
        );
        // Single-pass expansion prevents `$...$` output from expanding `%...%` and vice versa.
        assert_eq!(
            render("$t$_%username%", &dotted_host, Media::Image).unwrap(),
            "%username%_$yyyy$.png"
        );
    }
}
