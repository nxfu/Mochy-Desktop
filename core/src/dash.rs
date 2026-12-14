// Static, clear fragmented audio manifests used by source modules.

use roxmltree::{Document, Node};
use url::Url;

const MAX_PARTS: usize = 20_000;

#[derive(Debug)]
pub struct Part {
    pub url: Url,
    pub range: Option<(u64, u64)>,
}

#[derive(Debug)]
pub struct Manifest {
    pub parts: Vec<Part>,
    pub duration: Option<f64>,
    pub codec: Option<String>,
    pub sample_rate: Option<i64>,
    pub bandwidth: Option<i64>,
}

fn child<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
    node.children().find(|n| n.has_tag_name(name))
}

fn join(base: &Url, path: &str) -> Option<Url> {
    if path.len() > 8192 {
        return None;
    }
    let url = base.join(path.trim()).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

fn part(base: &Url, path: &str, range: Option<&str>) -> Option<Part> {
    if path.trim().is_empty() && range.is_none() {
        return None;
    }
    let range = match range {
        Some(value) => {
            let (start, end) = value.split_once('-')?;
            let (start, end) = (start.parse::<u64>().ok()?, end.parse::<u64>().ok()?);
            if end < start || end.checked_sub(start)?.checked_add(1).is_none() {
                return None;
            }
            Some((start, end))
        }
        None => None,
    };
    Some(Part {
        url: join(base, path)?,
        range,
    })
}

pub fn parse(xml: &str, url: &Url) -> Option<Manifest> {
    parse_with_atmos_preference(xml, url, false)
}

pub fn parse_with_atmos_preference(xml: &str, url: &Url, prefer_atmos: bool) -> Option<Manifest> {
    let doc = Document::parse(xml).ok()?;
    let root = doc.root_element();
    if !root.has_tag_name("MPD") || !matches!(root.attribute("type"), None | Some("static")) {
        return None;
    }
    let mut periods = root.children().filter(|n| n.has_tag_name("Period"));
    let period = periods.next()?;
    if periods.next().is_some() {
        return None;
    }
    let duration = period
        .attribute("duration")
        .or_else(|| root.attribute("mediaPresentationDuration"))
        .and_then(seconds);
    let mut candidates = period
        .children()
        .filter(|n| n.has_tag_name("AdaptationSet"))
        .flat_map(|set| {
            set.children()
                .filter(|n| n.has_tag_name("Representation"))
                .map(move |rep| (set, rep))
        })
        .filter_map(|(set, rep)| {
            let attr = |name| rep.attribute(name).or_else(|| set.attribute(name));
            let codec = attr("codecs");
            let supported = codec.is_some_and(|c| {
                let c = c.to_ascii_lowercase();
                matches!(c.as_str(), "flac" | "alac" | "opus" | "ec-3" | "eac3" | "eac3-joc") || c.starts_with("mp4a.40.")
            });
            if codec.is_some() && !supported
                || attr("mimeType").is_some_and(|m| m != "audio/mp4")
                || attr("contentType").is_some_and(|m| m != "audio")
                || [period, set, rep]
                    .iter()
                    .any(|n| child(*n, "ContentProtection").is_some())
            {
                return None;
            }
            // A requested Atmos stream is delivered as E-AC-3 JOC. Prefer it
            // over a parallel stereo/lossless representation so its objects
            // reach the JOC renderer instead of being silently discarded.
            let is_atmos = codec.is_some_and(|c| matches!(c.to_ascii_lowercase().as_str(), "eac3-joc" | "ec-3" | "eac3"));
            if is_atmos && !prefer_atmos {
                return None;
            }
            let lossless = codec
                .is_some_and(|c| c.eq_ignore_ascii_case("flac") || c.eq_ignore_ascii_case("alac"));
            let bandwidth = attr("bandwidth")
                .and_then(|s| s.parse::<u32>().ok())
                .map(i64::from);
            let sample_rate = attr("audioSamplingRate")
                .and_then(|s| s.parse::<u32>().ok())
                .map(i64::from);
            let preference = match (prefer_atmos, is_atmos, lossless) {
                (true, true, _) => 2,
                (_, _, true) => 1,
                _ => 0,
            };
            Some(((preference, bandwidth), set, rep, codec, sample_rate))
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.0));
    candidates
        .into_iter()
        .find_map(|((_, bandwidth), set, rep, codec, sample_rate)| {
            let mut base = url.clone();
            for node in [root, period, set, rep] {
                if let Some(path) = child(node, "BaseURL").and_then(|n| n.text()) {
                    base = join(&base, path)?;
                }
            }
            let levels = [rep, set, period];
            let addressing = levels.iter().find_map(|n| {
                ["SegmentList", "SegmentTemplate", "SegmentBase"]
                    .into_iter()
                    .find(|name| child(*n, name).is_some())
            })?;
            let definitions: Vec<_> = levels
                .iter()
                .filter_map(|n| child(*n, addressing))
                .collect();
            let (parts, duration) = match addressing {
                "SegmentList" => (list_parts(&base, &definitions)?, duration),
                "SegmentTemplate" => template_parts(&base, rep, &definitions, duration)?,
                _ => return None,
            };
            (parts.len() > 1).then(|| Manifest {
                parts,
                duration,
                codec: codec.map(str::to_owned),
                sample_rate,
                bandwidth,
            })
        })
}

fn list_parts(base: &Url, lists: &[Node<'_, '_>]) -> Option<Vec<Part>> {
    let init = lists.iter().find_map(|n| child(*n, "Initialization"))?;
    let list = lists.iter().find(|n| child(**n, "SegmentURL").is_some())?;
    let mut parts = vec![part(
        base,
        init.attribute("sourceURL").unwrap_or(""),
        init.attribute("range"),
    )?];
    for segment in list.children().filter(|n| n.has_tag_name("SegmentURL")) {
        if parts.len() >= MAX_PARTS {
            return None;
        }
        parts.push(part(
            base,
            segment.attribute("media").unwrap_or(""),
            segment.attribute("mediaRange"),
        )?);
    }
    Some(parts)
}

fn template_parts(
    base: &Url,
    rep: Node<'_, '_>,
    templates: &[Node<'_, '_>],
    duration: Option<f64>,
) -> Option<(Vec<Part>, Option<f64>)> {
    let attr = |name| templates.iter().find_map(|n| n.attribute(name));
    let timeline = templates.iter().find_map(|n| child(*n, "SegmentTimeline"));
    let scale = attr("timescale").unwrap_or("1").parse::<u64>().ok()?;
    let number = attr("startNumber").unwrap_or("1").parse::<u64>().ok()?;
    let offset = attr("presentationTimeOffset")
        .unwrap_or("0")
        .parse::<u64>()
        .ok()?;
    let end = duration
        .map(|s| (s * scale as f64).ceil() as u64)
        .and_then(|d| d.checked_add(offset));
    let media = attr("media")?;
    let init = attr("initialization")?;
    let expand = |pattern, number, time| {
        expand(
            pattern,
            number,
            time,
            rep.attribute("id"),
            rep.attribute("bandwidth"),
        )
    };
    let mut parts = vec![part(base, &expand(init, number, 0)?, None)?];
    let mut append = |start: u64, step: u64, count: u64| -> Option<()> {
        if step == 0 || count > (MAX_PARTS - parts.len()) as u64 {
            return None;
        }
        for i in 0..count {
            let index = number.checked_add((parts.len() - 1) as u64)?;
            let time = start.checked_add(i.checked_mul(step)?)?;
            parts.push(part(base, &expand(media, index, time)?, None)?);
        }
        Some(())
    };
    if scale == 0 {
        return None;
    }
    let timeline_duration = if let Some(timeline) = timeline {
        let mut entries = timeline
            .children()
            .filter(|n| n.has_tag_name("S"))
            .peekable();
        let mut time = 0u64;
        while let Some(entry) = entries.next() {
            if let Some(t) = entry.attribute("t") {
                time = t.parse().ok()?;
            }
            let step = entry.attribute("d")?.parse::<u64>().ok()?;
            if step == 0 {
                return None;
            }
            let repeat = entry.attribute("r").unwrap_or("0").parse::<i64>().ok()?;
            let count = match repeat {
                -1 => {
                    let until = match entries.peek() {
                        Some(next) => next.attribute("t")?.parse::<u64>().ok()?,
                        None => end?,
                    };
                    until.checked_sub(time)?.div_ceil(step)
                }
                0.. => repeat as u64 + 1,
                _ => return None,
            };
            append(time, step, count)?;
            time = time.checked_add(step.checked_mul(count)?)?;
        }
        Some(time.saturating_sub(offset) as f64 / scale as f64)
    } else {
        let step = attr("duration")?.parse::<u64>().ok()?;
        append(0, step, end?.checked_sub(offset)?.div_ceil(step.max(1)))?;
        None
    };
    Some((parts, duration.or(timeline_duration)))
}

fn expand(
    pattern: &str,
    number: u64,
    time: u64,
    id: Option<&str>,
    bandwidth: Option<&str>,
) -> Option<String> {
    let mut out = String::new();
    let mut rest = pattern;
    while let Some((prefix, token)) = rest.split_once('$') {
        out.push_str(prefix);
        let (token, tail) = token.split_once('$')?;
        rest = tail;
        let (name, width) = match token.split_once('%') {
            Some((name, fmt)) => (
                name,
                fmt.strip_prefix('0')?
                    .strip_suffix('d')?
                    .parse::<usize>()
                    .ok()?,
            ),
            None => (token, 0),
        };
        if width > 20 {
            return None;
        }
        match name {
            "" => out.push('$'),
            "RepresentationID" => out.push_str(id?),
            "Number" => out.push_str(&format!("{number:0width$}")),
            "Time" => out.push_str(&format!("{time:0width$}")),
            "Bandwidth" => {
                let value = bandwidth?.parse::<u64>().ok()?;
                out.push_str(&format!("{value:0width$}"));
            }
            _ => return None,
        }
    }
    out.push_str(rest);
    Some(out)
}

fn seconds(duration: &str) -> Option<f64> {
    let mut rest = duration.strip_prefix("PT")?;
    let mut total = 0.0;
    for (suffix, unit) in [('H', 3600.0), ('M', 60.0), ('S', 1.0)] {
        if let Some((number, tail)) = rest.split_once(suffix) {
            total += number.parse::<f64>().ok()? * unit;
            rest = tail;
        }
    }
    (rest.is_empty() && total.is_finite() && total > 0.0).then_some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_inherited_template_and_open_ended_timeline() {
        let base = Url::parse("https://example.test/path/manifest?token=one").unwrap();
        let mpd = r#"<MPD mediaPresentationDuration="PT6S"><Period>
          <AdaptationSet mimeType="audio/mp4"><BaseURL>../media/</BaseURL>
          <SegmentTemplate initialization="$RepresentationID$/init" media="$RepresentationID$/$Number%03d$-$Time$?signed=1&amp;x=2">
            <SegmentTimeline><S d="2" r="-1"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="aac" codecs="mp4a.40.2" bandwidth="500000"/>
          <Representation id="flac" codecs="fLaC" bandwidth="400000"><SegmentTemplate startNumber="0"/></Representation>
          </AdaptationSet></Period></MPD>"#;
        let parsed = parse(mpd, &base).unwrap();
        assert_eq!(parsed.parts.len(), 4);
        assert_eq!(
            parsed.parts[3].url.as_str(),
            "https://example.test/media/flac/002-4?signed=1&x=2"
        );
    }

    #[test]
    fn checks_ranges_and_bounds() {
        let base = Url::parse("https://example.test/manifest").unwrap();
        let mpd = r#"<MPD><Period><AdaptationSet mimeType="audio/mp4"><Representation>
          <BaseURL>audio.mp4</BaseURL><SegmentList><Initialization range="0-99"/>
          <SegmentURL mediaRange="100-199"/></SegmentList></Representation></AdaptationSet></Period></MPD>"#;
        assert_eq!(parse(mpd, &base).unwrap().parts[1].range, Some((100, 199)));
        assert!(parse(&mpd.replace("100-199", "199-100"), &base).is_none());
        assert!(parse(&mpd.replace("<MPD>", r#"<MPD type="dynamic">"#), &base).is_none());
    }

    #[test]
    fn prefers_supported_eac3_atmos_over_flac_and_unhandled_ac4() {
        let base = Url::parse("https://example.test/audio.mpd").unwrap();
        let mpd = r#"<MPD mediaPresentationDuration="PT2S"><Period>
          <AdaptationSet mimeType="audio/mp4">
            <SegmentTemplate initialization="$RepresentationID$/init" media="$RepresentationID$/$Number$">
              <SegmentTimeline><S d="1" r="1"/></SegmentTimeline>
            </SegmentTemplate>
            <Representation id="flac" codecs="flac" bandwidth="3000000"/>
            <Representation id="ac4" codecs="ac-4" bandwidth="1800000"/>
            <Representation id="atmos" codecs="ec-3" bandwidth="768000"/>
          </AdaptationSet>
        </Period></MPD>"#;
        let parsed = parse_with_atmos_preference(mpd, &base, true).unwrap();
        assert_eq!(parsed.codec.as_deref(), Some("ec-3"));
        assert!(parsed.parts[0].url.as_str().contains("atmos/init"));
    }
}
