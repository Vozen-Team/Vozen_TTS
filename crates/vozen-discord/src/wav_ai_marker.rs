//! Machine-readable "AI-generated" marking for exported WAV files.
//!
//! EU AI Act art. 50(2) asks providers of systems that generate synthetic audio to mark the output
//! in a machine-readable format where technically feasible. Live voice in a Discord call has no
//! metadata channel, but `/tts-file` hands the user a WAV file, so every export carries a RIFF
//! `LIST/INFO` chunk naming the software (`ISFT`) and stating that the speech is synthetic
//! (`ICMT`). Audio samples and every other chunk are copied byte for byte.

/// `ISFT` (software) value written into every exported WAV.
pub const EXPORT_WAV_SOFTWARE: &str = "Vozen TTS";
/// `ICMT` (comment) value written into every exported WAV.
pub const EXPORT_WAV_COMMENT: &str = "AI-generated speech (synthetic voice)";

/// Returns a copy of `wav` with a `LIST/INFO` chunk that marks it as AI-generated speech.
///
/// Any existing `LIST/INFO` chunk is replaced so a file is never marked twice. A chunk whose
/// declared size runs past the end of the file is clamped to the bytes actually present. A `data`
/// chunk with a streaming placeholder size (0 or `u32::MAX`) is taken to run to the end of the
/// file, so samples are never parsed as chunk headers. The RIFF size is rewritten to match the
/// result. Returns `None` when the input is not a RIFF/WAVE file with a `data` chunk; callers then
/// deliver the original bytes unchanged.
#[must_use]
pub fn mark_ai_generated_wav(wav: &[u8]) -> Option<Vec<u8>> {
    if wav.len() < 12 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return None;
    }
    let mut out = Vec::with_capacity(wav.len() + 96);
    out.extend_from_slice(b"RIFF\0\0\0\0WAVE");
    let mut offset = 12;
    let mut saw_data = false;
    while offset + 8 <= wav.len() {
        let id = &wav[offset..offset + 4];
        let declared = u32::from_le_bytes(wav[offset + 4..offset + 8].try_into().ok()?);
        let body_start = offset + 8;
        let remaining = wav.len() - body_start;
        let placeholder = id == b"data" && (declared == 0 || declared == u32::MAX);
        let size = if placeholder {
            remaining
        } else {
            usize::try_from(declared)
                .unwrap_or(usize::MAX)
                .min(remaining)
        };
        let body = &wav[body_start..body_start + size];
        let existing_info = id == b"LIST" && body.starts_with(b"INFO");
        if !existing_info {
            out.extend_from_slice(id);
            out.extend_from_slice(&u32::try_from(size).ok()?.to_le_bytes());
            out.extend_from_slice(body);
            if size % 2 == 1 {
                out.push(0);
            }
        }
        saw_data |= id == b"data";
        offset = body_start.saturating_add(size).saturating_add(size % 2);
    }
    if !saw_data {
        return None;
    }
    out.extend_from_slice(&info_chunk());
    let riff_size = u32::try_from(out.len() - 8).ok()?;
    out[4..8].copy_from_slice(&riff_size.to_le_bytes());
    Some(out)
}

fn info_chunk() -> Vec<u8> {
    let mut body = b"INFO".to_vec();
    body.extend_from_slice(&info_entry(b"ISFT", EXPORT_WAV_SOFTWARE));
    body.extend_from_slice(&info_entry(b"ICMT", EXPORT_WAV_COMMENT));
    let mut chunk = b"LIST".to_vec();
    chunk.extend_from_slice(&(body.len() as u32).to_le_bytes());
    chunk.extend_from_slice(&body);
    chunk
}

/// One NUL-terminated INFO entry, padded to an even length as RIFF requires.
fn info_entry(id: &[u8; 4], text: &str) -> Vec<u8> {
    let size = text.len() + 1;
    let mut entry = id.to_vec();
    entry.extend_from_slice(&(size as u32).to_le_bytes());
    entry.extend_from_slice(text.as_bytes());
    entry.push(0);
    if size % 2 == 1 {
        entry.push(0);
    }
    entry
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// Minimal 16-bit mono PCM WAV with the given samples and optional extra chunks.
    fn wav(samples: &[u8], extra: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut chunks = Vec::new();
        chunks.extend_from_slice(b"fmt ");
        chunks.extend_from_slice(&16u32.to_le_bytes());
        chunks.extend_from_slice(&1u16.to_le_bytes()); // PCM
        chunks.extend_from_slice(&1u16.to_le_bytes()); // mono
        chunks.extend_from_slice(&22_050u32.to_le_bytes());
        chunks.extend_from_slice(&44_100u32.to_le_bytes());
        chunks.extend_from_slice(&2u16.to_le_bytes());
        chunks.extend_from_slice(&16u16.to_le_bytes());
        for (id, body) in extra {
            chunks.extend_from_slice(*id);
            chunks.extend_from_slice(&(body.len() as u32).to_le_bytes());
            chunks.extend_from_slice(body);
            if body.len() % 2 == 1 {
                chunks.push(0);
            }
        }
        chunks.extend_from_slice(b"data");
        chunks.extend_from_slice(&(samples.len() as u32).to_le_bytes());
        chunks.extend_from_slice(samples);
        let mut file = b"RIFF".to_vec();
        file.extend_from_slice(&((chunks.len() + 4) as u32).to_le_bytes());
        file.extend_from_slice(b"WAVE");
        file.extend_from_slice(&chunks);
        file
    }

    /// Independent RIFF reader used to check the marked file the way a media tool would.
    fn chunks(file: &[u8]) -> Vec<([u8; 4], Vec<u8>)> {
        assert_eq!(&file[0..4], b"RIFF");
        assert_eq!(&file[8..12], b"WAVE");
        let mut result = Vec::new();
        let mut offset = 12;
        while offset + 8 <= file.len() {
            let id: [u8; 4] = file[offset..offset + 4].try_into().unwrap();
            let size =
                u32::from_le_bytes(file[offset + 4..offset + 8].try_into().unwrap()) as usize;
            let body = file[offset + 8..offset + 8 + size].to_vec();
            result.push((id, body));
            offset += 8 + size + size % 2;
        }
        assert_eq!(offset, file.len(), "chunks must cover the whole file");
        result
    }

    fn info_entries(file: &[u8]) -> Vec<BTreeMap<String, String>> {
        chunks(file)
            .into_iter()
            .filter(|(id, body)| id == b"LIST" && body.starts_with(b"INFO"))
            .map(|(_, body)| {
                let mut entries = BTreeMap::new();
                let mut offset = 4;
                while offset + 8 <= body.len() {
                    let id = String::from_utf8(body[offset..offset + 4].to_vec()).unwrap();
                    let size = u32::from_le_bytes(body[offset + 4..offset + 8].try_into().unwrap())
                        as usize;
                    let text = &body[offset + 8..offset + 8 + size];
                    assert_eq!(text.last(), Some(&0), "INFO strings are NUL-terminated");
                    entries.insert(
                        id,
                        String::from_utf8(text[..text.len() - 1].to_vec()).unwrap(),
                    );
                    offset += 8 + size + size % 2;
                }
                entries
            })
            .collect()
    }

    #[test]
    fn marked_wav_carries_software_and_ai_comment_in_a_list_info_chunk() {
        let original = wav(&[1, 2, 3, 4, 5, 6], &[]);
        let marked = mark_ai_generated_wav(&original).expect("valid wav");
        let info = info_entries(&marked);
        assert_eq!(info.len(), 1);
        assert_eq!(info[0]["ISFT"], "Vozen TTS");
        assert_eq!(info[0]["ICMT"], "AI-generated speech (synthetic voice)");
        let riff_size = u32::from_le_bytes(marked[4..8].try_into().unwrap()) as usize;
        assert_eq!(riff_size, marked.len() - 8);
    }

    #[test]
    fn marking_keeps_audio_and_other_chunks_byte_for_byte() {
        let original = wav(&[9, 8, 7, 6], &[(b"fact", &[1, 0, 0, 0]), (b"odd ", &[42])]);
        let marked = mark_ai_generated_wav(&original).expect("valid wav");
        let before = chunks(&original);
        let after = chunks(&marked);
        assert_eq!(&after[..before.len()], &before[..]);
        assert_eq!(after.len(), before.len() + 1);
        assert_eq!(&marked[12..original.len()], &original[12..]);
    }

    #[test]
    fn marking_twice_replaces_the_previous_info_chunk() {
        let original = wav(&[0; 8], &[(b"LIST", b"INFOISFT\x04\x00\x00\x00old\x00")]);
        let once = mark_ai_generated_wav(&original).expect("valid wav");
        let twice = mark_ai_generated_wav(&once).expect("still valid");
        assert_eq!(once, twice);
        let info = info_entries(&twice);
        assert_eq!(info.len(), 1);
        assert_eq!(info[0]["ISFT"], "Vozen TTS");
    }

    #[test]
    fn oversized_data_chunk_is_clamped_to_the_bytes_present() {
        let mut streamed = wav(&[1, 2, 3, 4], &[]);
        let data_size = streamed.len() - 8;
        streamed[data_size..data_size + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        let marked = mark_ai_generated_wav(&streamed).expect("streamed wav");
        let parsed = chunks(&marked);
        let data = parsed.iter().find(|(id, _)| id == b"data").expect("data");
        assert_eq!(data.1, vec![1, 2, 3, 4]);
        assert_eq!(info_entries(&marked).len(), 1);
    }

    #[test]
    fn placeholder_data_size_runs_to_the_end_of_the_file() {
        for placeholder in [0u32, u32::MAX] {
            let samples = [b'L', b'I', b'S', b'T', 9, 0, 0, 0, 7, 7];
            let mut streamed = wav(&samples, &[]);
            let size_at = streamed.len() - samples.len() - 4;
            streamed[size_at..size_at + 4].copy_from_slice(&placeholder.to_le_bytes());
            let marked = mark_ai_generated_wav(&streamed).expect("streamed wav");
            let parsed = chunks(&marked);
            let data = parsed.iter().find(|(id, _)| id == b"data").expect("data");
            assert_eq!(data.1, samples.to_vec(), "samples must not become chunks");
            assert_eq!(info_entries(&marked).len(), 1);
        }
    }

    #[test]
    fn non_wav_input_is_left_to_the_caller() {
        assert_eq!(mark_ai_generated_wav(b"synthetic private audio"), None);
        assert_eq!(mark_ai_generated_wav(b"RIFF\x04\x00\x00\x00WAVE"), None);
        assert_eq!(mark_ai_generated_wav(b""), None);
    }
}
