use corti_core::{DiarizedTranscript, Speaker};
use corti_transcribe::segment::{SEGMENT_GAP, Word, merge_by_time, words_to_segments};
use serde::Deserialize;

use crate::error::{AwsError, Result};

#[derive(Debug, Deserialize)]
struct Root {
    results: Results,
}

#[derive(Debug, Deserialize)]
struct Results {
    // Present only when the job ran with channel identification.
    channel_labels: Option<ChannelLabels>,
    #[serde(default)]
    items: Vec<Item>,
}

#[derive(Debug, Deserialize)]
struct ChannelLabels {
    channels: Vec<Channel>,
}

#[derive(Debug, Deserialize)]
struct Channel {
    channel_label: String,
    #[serde(default)]
    items: Vec<Item>,
}

#[derive(Debug, Deserialize)]
struct Item {
    // Absent for punctuation.
    start_time: Option<String>,
    end_time: Option<String>,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    alternatives: Vec<Alternative>,
}

#[derive(Debug, Deserialize)]
struct Alternative {
    content: String,
}

pub fn parse_channel_transcript(json: &str) -> Result<DiarizedTranscript> {
    let root: Root = serde_json::from_str(json).map_err(AwsError::ParseTranscript)?;
    let channels = root
        .results
        .channel_labels
        .ok_or(AwsError::MissingChannelLabels)?
        .channels;

    let mut segments = Vec::new();
    for channel in &channels {
        let words = items_to_words(&channel.items);
        segments.extend(words_to_segments(
            &words,
            speaker_for(&channel.channel_label),
            SEGMENT_GAP,
        ));
    }
    Ok(DiarizedTranscript::new(merge_by_time(segments)))
}

pub fn parse_single_channel_transcript(json: &str) -> Result<DiarizedTranscript> {
    let root: Root = serde_json::from_str(json).map_err(AwsError::ParseTranscript)?;
    let words = items_to_words(&root.results.items);
    let segments = words_to_segments(&words, Speaker::Other("Them".to_string()), SEGMENT_GAP);
    // Already in time order; sorted anyway to match the channel path.
    Ok(DiarizedTranscript::new(merge_by_time(segments)))
}

// `ch_0` is the microphone.
fn speaker_for(channel_label: &str) -> Speaker {
    if channel_label == "ch_0" {
        Speaker::Me
    } else {
        Speaker::Other("Them".to_string())
    }
}

fn items_to_words(items: &[Item]) -> Vec<Word> {
    let mut out: Vec<Word> = Vec::new();

    for item in items {
        let content = match item.alternatives.first() {
            Some(a) if !a.content.is_empty() => a.content.as_str(),
            _ => continue,
        };

        if item.kind == "punctuation" {
            if let Some(w) = out.last_mut() {
                w.text.push_str(content);
            }
            continue;
        }

        let (start, end) = match (
            item.start_time.as_deref().and_then(parse_time),
            item.end_time.as_deref().and_then(parse_time),
        ) {
            (Some(s), Some(e)) => (s, e),
            _ => continue,
        };

        out.push(Word {
            start,
            end,
            text: content.to_string(),
        });
    }
    out
}

fn parse_time(s: &str) -> Option<f64> {
    s.parse::<f64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
    {
      "jobName": "demo",
      "results": {
        "transcripts": [{ "transcript": "ignored" }],
        "channel_labels": {
          "number_of_channels": 2,
          "channels": [
            {
              "channel_label": "ch_0",
              "items": [
                { "start_time": "0.0", "end_time": "0.4", "type": "pronunciation",
                  "alternatives": [{ "content": "Morning" }] },
                { "start_time": "0.4", "end_time": "0.8", "type": "pronunciation",
                  "alternatives": [{ "content": "team" }] },
                { "type": "punctuation", "alternatives": [{ "content": "." }] },
                { "start_time": "6.0", "end_time": "6.5", "type": "pronunciation",
                  "alternatives": [{ "content": "Thanks" }] }
              ]
            },
            {
              "channel_label": "ch_1",
              "items": [
                { "start_time": "2.0", "end_time": "2.5", "type": "pronunciation",
                  "alternatives": [{ "content": "Hello" }] },
                { "start_time": "2.5", "end_time": "2.9", "type": "pronunciation",
                  "alternatives": [{ "content": "there" }] }
              ]
            }
          ]
        }
      }
    }"#;

    #[test]
    fn maps_channels_to_me_and_them_and_interleaves_by_time() {
        let t = parse_channel_transcript(SAMPLE).unwrap();
        assert_eq!(t.segments.len(), 3);

        assert_eq!(t.segments[0].speaker, Speaker::Me);
        assert_eq!(t.segments[0].text, "Morning team.");
        assert_eq!(t.segments[0].start, 0.0);
        assert_eq!(t.segments[0].end, 0.8);

        assert_eq!(t.segments[1].speaker, Speaker::Other("Them".into()));
        assert_eq!(t.segments[1].text, "Hello there");
        assert_eq!(t.segments[1].start, 2.0);

        assert_eq!(t.segments[2].speaker, Speaker::Me);
        assert_eq!(t.segments[2].text, "Thanks");
        assert_eq!(t.segments[2].start, 6.0);
    }

    #[test]
    fn renders_to_markdown_via_core() {
        let t = parse_channel_transcript(SAMPLE).unwrap();
        let md = t.to_markdown();
        assert!(md.contains("**[00:00] Me:** Morning team."));
        assert!(md.contains("**[00:02] Them:** Hello there"));
        assert!(md.contains("**[00:06] Me:** Thanks"));
    }

    #[test]
    fn empty_channels_yield_empty_transcript() {
        let json = r#"{ "results": { "channel_labels": { "channels": [
            { "channel_label": "ch_0", "items": [] },
            { "channel_label": "ch_1", "items": [] }
        ] } } }"#;
        let t = parse_channel_transcript(json).unwrap();
        assert!(t.segments.is_empty());
        assert_eq!(t.to_markdown(), "_(no speech transcribed)_\n");
    }

    #[test]
    fn missing_channel_labels_is_an_error() {
        let json = r#"{ "results": { "transcripts": [{ "transcript": "hi" }] } }"#;
        assert!(parse_channel_transcript(json).is_err());
    }

    #[test]
    fn leading_punctuation_without_a_word_is_dropped() {
        let json = r#"{ "results": { "channel_labels": { "channels": [
            { "channel_label": "ch_0", "items": [
                { "type": "punctuation", "alternatives": [{ "content": "," }] },
                { "start_time": "1.0", "end_time": "1.3", "type": "pronunciation",
                  "alternatives": [{ "content": "Hi" }] }
            ] }
        ] } } }"#;
        let t = parse_channel_transcript(json).unwrap();
        assert_eq!(t.segments.len(), 1);
        assert_eq!(t.segments[0].text, "Hi");
    }

    #[test]
    fn single_channel_attributes_everything_to_them() {
        let json = r#"{ "results": {
            "transcripts": [{ "transcript": "ignored" }],
            "items": [
                { "start_time": "0.0", "end_time": "0.4", "type": "pronunciation",
                  "alternatives": [{ "content": "Hello" }] },
                { "start_time": "0.4", "end_time": "0.8", "type": "pronunciation",
                  "alternatives": [{ "content": "world" }] },
                { "type": "punctuation", "alternatives": [{ "content": "." }] },
                { "start_time": "5.0", "end_time": "5.3", "type": "pronunciation",
                  "alternatives": [{ "content": "Bye" }] }
            ]
        } }"#;
        let t = parse_single_channel_transcript(json).unwrap();
        assert_eq!(t.segments.len(), 2);
        assert_eq!(t.segments[0].speaker, Speaker::Other("Them".into()));
        assert_eq!(t.segments[0].text, "Hello world.");
        assert_eq!(t.segments[1].speaker, Speaker::Other("Them".into()));
        assert_eq!(t.segments[1].text, "Bye");
        assert_eq!(t.segments[1].start, 5.0);
    }

    #[test]
    fn single_channel_with_no_items_is_empty() {
        let t = parse_single_channel_transcript(r#"{ "results": { "transcripts": [] } }"#).unwrap();
        assert!(t.segments.is_empty());
    }
}
