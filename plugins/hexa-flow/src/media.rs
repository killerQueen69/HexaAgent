//! Configurable media filename cleaner and TV/Anime/Movie classifier.
use crate::rules::{MediaKind, REGEX_DFA_LIMIT};
use regex::{Regex, RegexBuilder};
use std::sync::OnceLock;

pub const DEFAULT_JUNK_WORDS: &str = "egydead,witanime,akwam,cima4u,mycima,shahid4u,arabseed,faselhd,cimaclub,movizland,topcinema,yts,rarbg,ettv,eztv,psa,pahe,galaxyrg,tigole,qxr,amzn,nf,dsnp,hmax,atvp,web-dl,webrip,web,bluray,bdrip,brrip,dvdrip,hdrip,hdtv,cam,ts,tc,hd,uhd,fhd,sd,2160p,1080p,720p,480p,360p,4k,8k,10bit,8bit,hdr,dv,x264,x265,h264,h265,hevc,av1,xvid,aac,ac3,eac3,dts,ddp5.1,5.1,7.1,extended,unrated,directors.cut,remastered,proper,repack,multi,dubbed,subbed,vostfr,arabic,english,source";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaInfo {
    pub kind: MediaKind,
    pub title: String,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub year: Option<String>,
    pub clean_stem: String,
}

fn re_brackets() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        RegexBuilder::new(r"[\s\-_]*(\[[^\]]*\]|【[^】]*】|［[^］]*］)[\s\-_]*")
            .dfa_size_limit(REGEX_DFA_LIMIT)
            .build()
            .unwrap()
    })
}

fn re_dots() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[._]+").unwrap())
}

fn re_space() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").unwrap())
}

fn re_trim() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[\s\-–—(:]+|[\s\-–—(:]+$").unwrap())
}

fn re_tv() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        RegexBuilder::new(
            r"^(.*?)\s+(?:[Ss](\d{1,2})\s*[-.]?\s*[Ee](\d{1,3})|(\d{1,2})x(\d{1,3}))\b",
        )
        .dfa_size_limit(REGEX_DFA_LIMIT)
        .build()
        .unwrap()
    })
}

fn re_anime() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        RegexBuilder::new(
            r"(?i)^(.*?)(?:\s+(?:[Ss](?:eason)?\s*(\d{1,2})))?\s+(?:(?:EP|Episode|E)\s*(\d{1,4})|-\s*(\d{1,4}))\b",
        )
        .dfa_size_limit(REGEX_DFA_LIMIT)
        .build()
        .unwrap()
    })
}

fn re_movie() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        RegexBuilder::new(r"^(.*?)\s+\(?((?:19\d{2}|20[0-2]\d))\)?\b")
            .dfa_size_limit(REGEX_DFA_LIMIT)
            .build()
            .unwrap()
    })
}

pub(crate) fn build_junk_regex_pattern(words_raw: &str) -> Option<String> {
    let tokens: Vec<String> = words_raw
        .split([',', '|', '\n', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(regex::escape)
        .collect();
    if tokens.is_empty() {
        return None;
    }
    Some(format!(
        r"(?i)\b({})\b(\.(com|net|org|me|tv|io|co))?",
        tokens.join("|")
    ))
}

fn build_junk_regex(words_raw: &str) -> Option<Regex> {
    let pattern = build_junk_regex_pattern(words_raw)?;
    RegexBuilder::new(&pattern)
        .dfa_size_limit(REGEX_DFA_LIMIT)
        .build()
        .ok()
}

fn default_junk_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| build_junk_regex(DEFAULT_JUNK_WORDS).unwrap())
}

fn clean_title(raw: &str, strip_brackets: bool) -> String {
    let s = if strip_brackets {
        re_brackets().replace_all(raw, " ")
    } else {
        std::borrow::Cow::Borrowed(raw)
    };
    let s = re_trim().replace_all(&s, "");
    let s = re_space().replace_all(&s, " ").trim().to_string();
    if s.is_empty() { "Unknown".into() } else { s }
}

#[cfg(test)]
pub fn parse_media(stem: &str, strip_brackets: bool, junk_words: &str) -> MediaInfo {
    parse_media_with_regex(stem, strip_brackets, junk_words, None)
}

pub fn parse_media_with_regex(
    stem: &str,
    strip_brackets: bool,
    junk_words: &str,
    cached_junk: Option<&Regex>,
) -> MediaInfo {
    let s1 = if strip_brackets {
        re_brackets().replace_all(stem, " ")
    } else {
        std::borrow::Cow::Borrowed(stem)
    };
    let s1_spaced = s1.replace('_', " ");

    let trimmed_junk = junk_words.trim();
    let custom_re;
    let s2 = if trimmed_junk.is_empty() {
        std::borrow::Cow::Owned(s1_spaced)
    } else if let Some(re) = cached_junk {
        std::borrow::Cow::Owned(re.replace_all(&s1_spaced, " ").into_owned())
    } else if trimmed_junk == DEFAULT_JUNK_WORDS {
        std::borrow::Cow::Owned(
            default_junk_regex()
                .replace_all(&s1_spaced, " ")
                .into_owned(),
        )
    } else {
        custom_re = build_junk_regex(trimmed_junk);
        if let Some(re) = &custom_re {
            std::borrow::Cow::Owned(re.replace_all(&s1_spaced, " ").into_owned())
        } else {
            std::borrow::Cow::Owned(s1_spaced)
        }
    };

    let s3 = re_dots().replace_all(&s2, " ");
    let cleaned = re_space()
        .replace_all(&s3, " ")
        .trim_matches(&[' ', '-', '–', '—'][..])
        .to_string();

    let clean_stem = if cleaned.is_empty() {
        clean_title(stem, strip_brackets)
    } else {
        clean_title(&cleaned, strip_brackets)
    };

    if let Some(caps) = re_tv().captures(&cleaned) {
        let title = clean_title(&caps[1], strip_brackets);
        let season: u32 = caps
            .get(2)
            .or_else(|| caps.get(4))
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(1);
        let episode: u32 = caps
            .get(3)
            .or_else(|| caps.get(5))
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(1);
        return MediaInfo {
            kind: MediaKind::TvShow,
            title,
            season: Some(season),
            episode: Some(episode),
            year: None,
            clean_stem,
        };
    }

    if let Some(caps) = re_anime().captures(&cleaned) {
        let title = clean_title(&caps[1], strip_brackets);
        let season: u32 = caps
            .get(2)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(1);
        let episode: u32 = caps
            .get(3)
            .or_else(|| caps.get(4))
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(1);
        return MediaInfo {
            kind: MediaKind::Anime,
            title,
            season: Some(season),
            episode: Some(episode),
            year: None,
            clean_stem,
        };
    }

    if let Some(caps) = re_movie().captures(&cleaned) {
        let title = clean_title(&caps[1], strip_brackets);
        let year = caps[2].to_owned();
        return MediaInfo {
            kind: MediaKind::Movie,
            title,
            season: None,
            episode: None,
            year: Some(year),
            clean_stem,
        };
    }

    MediaInfo {
        kind: MediaKind::AnyVideo,
        title: clean_stem.clone(),
        season: None,
        episode: None,
        year: None,
        clean_stem,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tv_anime_movie_and_unsorted() {
        let tv = parse_media(
            "[RARBG] Breaking.Bad.S02E05.1080p.BluRay.x265",
            true,
            DEFAULT_JUNK_WORDS,
        );
        assert_eq!(tv.kind, MediaKind::TvShow);
        assert_eq!(tv.title, "Breaking Bad");
        assert_eq!(tv.season, Some(2));
        assert_eq!(tv.episode, Some(5));

        let tv2 = parse_media("Severance.1x09.720p.WEB-DL", true, DEFAULT_JUNK_WORDS);
        assert_eq!(tv2.kind, MediaKind::TvShow);
        assert_eq!(tv2.title, "Severance");
        assert_eq!(tv2.season, Some(1));
        assert_eq!(tv2.episode, Some(9));

        let anime = parse_media(
            "[WitAnime] Jujutsu Kaisen Season 2 EP 14 [1080p]",
            true,
            DEFAULT_JUNK_WORDS,
        );
        assert_eq!(anime.kind, MediaKind::Anime);
        assert_eq!(anime.title, "Jujutsu Kaisen");
        assert_eq!(anime.season, Some(2));
        assert_eq!(anime.episode, Some(14));

        let anime2 = parse_media(
            "[SubsPlease] Frieren - 28 (1080p)",
            true,
            DEFAULT_JUNK_WORDS,
        );
        assert_eq!(anime2.kind, MediaKind::Anime);
        assert_eq!(anime2.title, "Frieren");
        assert_eq!(anime2.season, Some(1));
        assert_eq!(anime2.episode, Some(28));

        let movie = parse_media(
            "Dune.Part.Two.2024.2160p.WEB-DL.x265-YTS",
            true,
            DEFAULT_JUNK_WORDS,
        );
        assert_eq!(movie.kind, MediaKind::Movie);
        assert_eq!(movie.title, "Dune Part Two");
        assert_eq!(movie.year.as_deref(), Some("2024"));

        let fallback = parse_media("[Demo] random_clip_1080p", true, DEFAULT_JUNK_WORDS);
        assert_eq!(fallback.kind, MediaKind::AnyVideo);
        assert_eq!(fallback.clean_stem, "random clip");
    }
}
