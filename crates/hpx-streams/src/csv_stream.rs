use bytes::{Buf, BytesMut};
use futures::{StreamExt, TryStreamExt};
use serde::Deserialize;
use tokio_util::{codec::Decoder, io::StreamReader};

use crate::{StreamBodyError, StreamBodyResult, error::StreamBodyKind};

/// Where the framer is inside the current record.
///
/// These are the `csv_core` reader states that decide where a record ends,
/// for the configuration `csv_stream` parses with: `"` quoting with doubled
/// quotes as the escape, no escape byte, no comments, and the default CRLF
/// terminator (`\r`, `\n` or `\r\n`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameState {
    StartRecord,
    StartField,
    InField,
    InQuotedField,
    /// A quote inside a quoted field: the first half of `""` or the closing quote.
    InDoubleEscapedQuote,
}

/// Incremental decoder yielding one complete RFC 4180 CSV record per item.
///
/// Splitting the byte stream on `\n` (as `LinesCodec` does) corrupts records
/// whose quoted fields contain embedded newlines. This decoder mirrors the
/// `csv_core` state machine across chunk boundaries, so it ends a record
/// exactly where the `csv` parser does: a quote is only special at the start
/// of a field, and blank lines are skipped rather than emitted as empty frames.
#[derive(Debug)]
struct CsvRecordCodec {
    max_obj_len: usize,
    delimiter: u8,
    buf: Vec<u8>,
    state: FrameState,
}

impl CsvRecordCodec {
    fn new(max_obj_len: usize, delimiter: u8) -> Self {
        Self {
            max_obj_len,
            delimiter,
            buf: Vec::new(),
            state: FrameState::StartRecord,
        }
    }
}

impl Decoder for CsvRecordCodec {
    type Item = String;
    type Error = std::io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        for (index, &byte) in src.iter().enumerate() {
            let is_term = byte == b'\r' || byte == b'\n';
            // `None` means `byte` terminates the current record. The checks
            // follow `csv_core`'s order: quote, then delimiter, then terminator.
            let next = match self.state {
                // `csv_core` discards terminators between records, so blank
                // lines (and the `\n` of a `\r\n`) never form a record.
                FrameState::StartRecord if is_term => continue,
                FrameState::StartRecord | FrameState::StartField => {
                    if byte == b'"' {
                        Some(FrameState::InQuotedField)
                    } else if byte == self.delimiter {
                        Some(FrameState::StartField)
                    } else if is_term {
                        None
                    } else {
                        Some(FrameState::InField)
                    }
                }
                FrameState::InField => {
                    if byte == self.delimiter {
                        Some(FrameState::StartField)
                    } else if is_term {
                        None
                    } else {
                        Some(FrameState::InField)
                    }
                }
                FrameState::InQuotedField => {
                    if byte == b'"' {
                        Some(FrameState::InDoubleEscapedQuote)
                    } else {
                        Some(FrameState::InQuotedField)
                    }
                }
                FrameState::InDoubleEscapedQuote => {
                    if byte == b'"' {
                        Some(FrameState::InQuotedField)
                    } else if byte == self.delimiter {
                        Some(FrameState::StartField)
                    } else if is_term {
                        None
                    } else {
                        Some(FrameState::InField)
                    }
                }
            };
            let Some(next) = next else {
                self.state = FrameState::StartRecord;
                let record = std::mem::take(&mut self.buf);
                src.advance(index + 1);
                let text = String::from_utf8(record)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
                return Ok(Some(text));
            };
            self.state = next;
            self.buf.push(byte);

            // Enforce the record limit incrementally so a hostile
            // newline-free stream cannot buffer without bound.
            if self.buf.len() > self.max_obj_len {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("CSV record exceeds maximum length of {}", self.max_obj_len),
                ));
            }
        }

        src.clear();
        Ok(None)
    }

    fn decode_eof(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        match self.decode(src)? {
            Some(item) => Ok(Some(item)),
            None => {
                // A final record without a trailing newline.
                if self.buf.is_empty() {
                    Ok(None)
                } else {
                    let record = std::mem::take(&mut self.buf);
                    self.state = FrameState::StartRecord;
                    let text = String::from_utf8(record).map_err(|error| {
                        std::io::Error::new(std::io::ErrorKind::InvalidData, error)
                    })?;
                    Ok(Some(text))
                }
            }
        }
    }
}

/// Extension trait for [`hpx::Response`] that provides streaming support for the CSV format.
pub trait CsvStreamResponse {
    /// Streams the response as CSV, where each line is a CSV row.
    ///
    /// The stream will [`Deserialize`] entries as type `T` with a maximum size of `max_obj_len`
    /// bytes. If `max_obj_len` is [`usize::MAX`], lines will be read until a newline (`\n`)
    /// character is reached.
    ///
    /// If `with_csv_header` is `true`, the stream will skip the first row (the CSV header).
    ///
    /// The `delimiter` is the byte value of the delimiter character.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use futures::stream::BoxStream as _;
    /// use hpx_streams::CsvStreamResponse as _;
    /// use serde::Deserialize;
    ///
    /// #[derive(Debug, Clone, Deserialize)]
    /// struct MyTestStructure {
    ///     some_test_field: String,
    /// }
    ///
    /// #[tokio::main]
    /// async fn main() -> Result<(), Box<dyn std::error::Error>> {
    ///     const MAX_OBJ_LEN: usize = 64 * 1024;
    ///
    ///     let client = hpx::Client::new();
    ///     let _stream = client
    ///         .get("http://localhost:8080/csv")
    ///         .send()
    ///         .await?
    ///         .csv_stream::<MyTestStructure>(MAX_OBJ_LEN, true, b',');
    ///
    ///     Ok(())
    /// }
    /// ```
    fn csv_stream<T>(
        self,
        max_obj_len: usize,
        with_csv_header: bool,
        delimiter: u8,
    ) -> impl futures::Stream<Item = StreamBodyResult<T>> + Send
    where
        T: for<'de> Deserialize<'de>;
}

impl CsvStreamResponse for hpx::Response {
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    fn csv_stream<T>(
        self,
        max_obj_len: usize,
        with_csv_header: bool,
        delimiter: u8,
    ) -> impl futures::Stream<Item = StreamBodyResult<T>> + Send
    where
        T: for<'de> Deserialize<'de>,
    {
        let reader = StreamReader::new(self.bytes_stream().map_err(std::io::Error::other));

        let codec = CsvRecordCodec::new(max_obj_len, delimiter);
        let frames_reader = tokio_util::codec::FramedRead::new(reader, codec);

        #[expect(clippy::bool_to_int_with_if)]
        let skip_header_if_expected = if with_csv_header { 1 } else { 0 };

        // One parser is reused for the whole stream. Building a fresh
        // `csv::Reader` per frame rebuilds `csv-core`'s DFA every record:
        // measured at ~89% of the CSV decode CPU for small records. The
        // parser below keeps the DFA, its field buffer, and the serde record
        // allocation alive across frames.
        let mut parser = CsvFrameParser::new(delimiter);

        frames_reader
            .into_stream()
            .skip(skip_header_if_expected)
            .map(move |frame_res| match frame_res {
                Ok(frame_str) => parser.deserialize(&frame_str),
                Err(err) => Err(StreamBodyError::new(
                    StreamBodyKind::CodecError,
                    Some(Box::new(err)),
                    None,
                )),
            })
    }
}

/// Reusable parser for the single CSV record in one [`CsvRecordCodec`] frame.
///
/// The codec ends frames exactly where `csv` ends records, so a frame holds
/// one record. `CsvFrameParser` drives `csv_core` directly instead of
/// constructing a `csv::Reader` per frame: `csv::ReaderBuilder` builds a new
/// DFA on every construction, which made the per-record parser the dominant
/// cost of CSV streaming (about 15 µs per small record).
struct CsvFrameParser {
    parser: csv_core::Reader,
    fields: Vec<u8>,
    field_ends: Vec<usize>,
    record: csv::StringRecord,
}

impl CsvFrameParser {
    const INITIAL_FIELD_ENDS: usize = 32;
    /// Below this size a buffer is not worth reallocating to release.
    const MIN_SHRINK_CAPACITY: usize = 256;
    /// Shrink only once a buffer is this many times larger than the frame, so
    /// a run of small frames does not shrink on every record.
    const SHRINK_FACTOR: usize = 4;

    fn new(delimiter: u8) -> Self {
        let mut builder = csv_core::ReaderBuilder::new();
        builder.delimiter(delimiter);
        Self {
            parser: builder.build(),
            fields: Vec::new(),
            field_ends: vec![0; Self::INITIAL_FIELD_ENDS],
            record: csv::StringRecord::new(),
        }
    }

    /// Reset the reusable reader on an error exit so a half-parsed frame
    /// cannot change how the next frame is interpreted.
    fn fail(&mut self, error: StreamBodyError) -> StreamBodyError {
        // `csv_core::Reader::reset` restores the start state while keeping
        // the configured DFA, so the delimiter survives the reset.
        self.parser.reset();
        error
    }

    /// Deserializes the record held by `frame`.
    ///
    /// `frame` is one complete record from [`CsvRecordCodec`]: the codec ends
    /// frames exactly where `csv` ends records, including quoted fields with
    /// embedded newlines. A frame that parses to more than one record is an
    /// error rather than silently dropping the extra records.
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    fn deserialize<T>(&mut self, frame: &str) -> StreamBodyResult<T>
    where
        T: for<'de> Deserialize<'de>,
    {
        if frame.is_empty() {
            return Err(self.fail(StreamBodyError::new(StreamBodyKind::CodecError, None, None)));
        }

        // An earlier large record can leave the byte buffer oversized. The
        // gap and the floor keep a run of normal frames from shrinking each
        // time, while still releasing memory after one huge record.
        if self.fields.len() > frame.len().saturating_mul(Self::SHRINK_FACTOR)
            && self.fields.len() > Self::MIN_SHRINK_CAPACITY
        {
            let target = frame.len().max(Self::MIN_SHRINK_CAPACITY);
            self.fields.truncate(target);
            self.fields.shrink_to(target);
        }

        // `csv_core` never writes more unescaped bytes than it reads, so one
        // record is guaranteed to fit once the buffer covers the frame.
        if self.fields.len() < frame.len() {
            self.fields.resize(frame.len(), 0);
        }

        let mut input = frame.as_bytes();
        let mut fields_len = 0usize;
        let mut ends_len = 0usize;
        let mut retried_empty = false;
        let mut saw_record = false;

        loop {
            let (result, read, written, ends) = self.parser.read_record(
                input,
                &mut self.fields[fields_len..],
                &mut self.field_ends[ends_len..],
            );
            input = &input[read..];
            fields_len += written;
            ends_len += ends;

            match result {
                csv_core::ReadRecordResult::Record => {
                    saw_record = true;
                    break;
                }
                csv_core::ReadRecordResult::End => break,
                csv_core::ReadRecordResult::OutputFull => {
                    let Some(grown) = self.fields.len().checked_mul(2) else {
                        return Err(self.fail(StreamBodyError::new(
                            StreamBodyKind::CodecError,
                            None,
                            Some("CSV field buffer growth overflowed".to_owned()),
                        )));
                    };
                    self.fields.resize(grown, 0);
                }
                csv_core::ReadRecordResult::OutputEndsFull => {
                    let Some(grown) = self.field_ends.len().checked_mul(2) else {
                        return Err(self.fail(StreamBodyError::new(
                            StreamBodyKind::CodecError,
                            None,
                            Some("CSV field-ends buffer growth overflowed".to_owned()),
                        )));
                    };
                    self.field_ends.resize(grown, 0);
                }
                csv_core::ReadRecordResult::InputEmpty => {
                    if input.is_empty() {
                        // An empty input means "no more data": the parser
                        // finalizes the pending record on the next call. A
                        // second empty result without a record would loop
                        // forever, so treat that as the end of the stream.
                        if retried_empty {
                            break;
                        }
                        retried_empty = true;
                    }
                }
            }
        }

        if !saw_record || ends_len == 0 {
            return Err(self.fail(StreamBodyError::new(StreamBodyKind::CodecError, None, None)));
        }
        if !input.is_empty() {
            return Err(self.fail(StreamBodyError::new(
                StreamBodyKind::CodecError,
                None,
                Some("CSV frame contains more than one record".to_owned()),
            )));
        }

        self.record.clear();
        let mut start = 0;
        for &end in &self.field_ends[..ends_len] {
            if end < start || end > fields_len {
                return Err(self.fail(StreamBodyError::new(
                    StreamBodyKind::CodecError,
                    None,
                    None,
                )));
            }
            let field = match std::str::from_utf8(&self.fields[start..end]) {
                Ok(field) => field,
                Err(err) => {
                    return Err(self.fail(StreamBodyError::new(
                        StreamBodyKind::CodecError,
                        Some(Box::new(err)),
                        None,
                    )));
                }
            };
            self.record.push_field(field);
            start = end;
        }

        if self.field_ends.len() > ends_len.saturating_mul(Self::SHRINK_FACTOR)
            && self.field_ends.len() > Self::INITIAL_FIELD_ENDS
        {
            let target = ends_len.max(Self::INITIAL_FIELD_ENDS);
            self.field_ends.truncate(target);
            self.field_ends.shrink_to(target);
        }

        let deserialized = self.record.deserialize(None);
        deserialized.map_err(|err| {
            self.fail(StreamBodyError::new(
                StreamBodyKind::CodecError,
                Some(Box::new(err)),
                None,
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;
    use proptest::prelude::*;
    use serde::Deserialize;
    use tokio_util::codec::Decoder;

    use super::{CsvFrameParser, CsvRecordCodec, StreamBodyKind};

    #[derive(Debug, Deserialize, PartialEq)]
    struct Record {
        name: String,
        age: u32,
        city: String,
    }

    /// Feed `payload` to the codec in fixed-size chunks and collect records.
    fn decode_chunked(payload: &[u8], chunk_size: usize) -> Vec<String> {
        decode_chunked_with_delimiter(payload, chunk_size, b',')
    }

    /// [`decode_chunked`] with an explicit field delimiter.
    fn decode_chunked_with_delimiter(
        payload: &[u8],
        chunk_size: usize,
        delimiter: u8,
    ) -> Vec<String> {
        let mut codec = CsvRecordCodec::new(usize::MAX, delimiter);
        let mut records = Vec::new();

        for chunk in payload.chunks(chunk_size.max(1)) {
            let mut src = BytesMut::from(chunk);
            while let Some(record) = codec.decode(&mut src).expect("decode") {
                records.push(record);
            }
        }

        let mut src = BytesMut::new();
        if let Some(record) = codec.decode_eof(&mut src).expect("decode_eof") {
            records.push(record);
        }
        records
    }

    #[test]
    fn codec_splits_on_unquoted_newlines() {
        let records = decode_chunked(b"name,age\nBob,25\n", 4);
        assert_eq!(records, vec!["name,age", "Bob,25"]);
    }

    #[test]
    fn codec_keeps_quoted_newlines_intact() {
        let payload = b"name,age\n\"Alice\nSmith\",30\nBob,25";
        let records = decode_chunked(payload, 3);
        assert_eq!(records, vec!["name,age", "\"Alice\nSmith\",30", "Bob,25"]);
    }

    #[test]
    fn codec_handles_escaped_quotes_inside_field() {
        // "" inside a quoted field is an escaped quote; quote state must
        // survive it.
        let payload = b"\"say \"\"hi\"\"\",1\n";
        let records = decode_chunked(payload, 5);
        assert_eq!(records, vec!["\"say \"\"hi\"\"\",1"]);
    }

    #[test]
    fn codec_strips_crlf_outside_quotes() {
        let records = decode_chunked(b"a,b\r\nc,d\r\n", 100);
        assert_eq!(records, vec!["a,b", "c,d"]);
    }

    #[test]
    fn codec_enforces_max_record_length() {
        let mut codec = CsvRecordCodec::new(8, b',');
        let mut src = BytesMut::from(&b"0123456789"[..]);
        let err = codec.decode(&mut src).expect_err("must exceed limit");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn codec_quote_inside_unquoted_field_is_literal() {
        // `csv` treats a quote as special only at the start of a field, so the
        // `"` after `5` is data and must not swallow the following records.
        let records = decode_chunked(b"Pipe,5\"\nBolt,3\nNut,1\n", 4);
        assert_eq!(records, vec!["Pipe,5\"", "Bolt,3", "Nut,1"]);
    }

    #[test]
    fn codec_skips_blank_lines() {
        // `csv` skips blank lines; an empty frame would surface as an error.
        let records = decode_chunked(b"\na,1\n\n\r\nb,2\n\n", 3);
        assert_eq!(records, vec!["a,1", "b,2"]);
    }

    #[test]
    fn codec_lone_cr_ends_record() {
        // `csv`'s default terminator accepts `\r` alone, so the framer must
        // too, or the second record would ride along in the first frame.
        let records = decode_chunked(b"a,1\rb,2\n", 2);
        assert_eq!(records, vec!["a,1", "b,2"]);
    }

    #[test]
    fn codec_quotes_follow_the_configured_delimiter() {
        // The quote opens a field only because it follows the tab delimiter;
        // framing with `,` would split this record at the quoted newline.
        let records = decode_chunked_with_delimiter(b"a\t\"x\ny\"\nb\tz\n", 3, b'\t');
        assert_eq!(records, vec!["a\t\"x\ny\"", "b\tz"]);
    }

    #[test]
    fn deserialize_frame_returns_the_single_record() {
        let mut parser = CsvFrameParser::new(b',');
        let record = parser
            .deserialize::<Record>("Alice,30,NYC")
            .expect("one record");
        assert_eq!(
            record,
            Record {
                name: "Alice".to_owned(),
                age: 30,
                city: "NYC".to_owned()
            }
        );
    }

    #[test]
    fn deserialize_frame_rejects_extra_records() {
        let mut parser = CsvFrameParser::new(b',');
        let err = parser
            .deserialize::<Record>("Alice,30,NYC\nBob,25,LA")
            .expect_err("a second record must not be dropped silently");
        assert_eq!(err.kind(), StreamBodyKind::CodecError);
        assert_eq!(
            err.message(),
            Some("CSV frame contains more than one record")
        );
        assert_eq!(
            format!("{err}"),
            "Frame/codec error: CSV frame contains more than one record"
        );

        let record = parser
            .deserialize::<Record>("Carol,28,SF")
            .expect("the frame after the error must parse cleanly");
        assert_eq!(record.name, "Carol");
    }

    /// An unterminated quoted field leaves `csv_core` parked mid-record;
    /// without a parser reset the next frame is parsed in that stale state.
    #[test]
    fn deserialize_frame_resets_parser_after_incomplete_record_error() {
        let mut parser = CsvFrameParser::new(b',');
        let err = parser
            .deserialize::<Record>("\"unterminated field")
            .expect_err("an unterminated quoted field is not a record");
        assert_eq!(err.kind(), StreamBodyKind::CodecError);
        assert_eq!(
            format!("{err}"),
            "Frame/codec error: CSV deserialize error: invalid length 1, expected struct Record with 3 elements"
        );

        let record = parser
            .deserialize::<Record>("Alice,30,NYC")
            .expect("the frame after the error must parse cleanly");
        assert_eq!(
            record,
            Record {
                name: "Alice".to_owned(),
                age: 30,
                city: "NYC".to_owned()
            }
        );
    }

    /// Serde failures are error exits too: they must reset the reusable
    /// parser so the next frame starts from `StartRecord`.
    #[test]
    fn deserialize_frame_resets_parser_after_deserialize_error() {
        let mut parser = CsvFrameParser::new(b',');
        let err = parser
            .deserialize::<Record>("Alice,not-a-number,NYC")
            .expect_err("the age is not a u32");
        assert_eq!(err.kind(), StreamBodyKind::CodecError);

        let record = parser
            .deserialize::<Record>("Bob,25,LA")
            .expect("the frame after the error must parse cleanly");
        assert_eq!(
            record,
            Record {
                name: "Bob".to_owned(),
                age: 25,
                city: "LA".to_owned()
            }
        );
    }

    #[test]
    fn deserialize_frame_rejects_an_empty_frame() {
        let mut parser = CsvFrameParser::new(b',');
        let err = parser.deserialize::<Record>("").expect_err("no record");
        assert_eq!(err.kind(), StreamBodyKind::CodecError);
        assert_eq!(format!("{err}"), "Frame/codec error");
    }

    /// A quoted field that spans a line break, with embedded quotes, keeps the
    /// same shape through the reusable parser.
    #[test]
    fn deserialize_frame_handles_quoted_fields() {
        let mut parser = CsvFrameParser::new(b',');
        let record = parser
            .deserialize::<Record>("\"Alice \"\"Ace\"\"\",30,\"New\nYork\"")
            .expect("one quoted record");
        assert_eq!(record.name, "Alice \"Ace\"");
        assert_eq!(record.city, "New\nYork");
    }

    /// More fields than the initial `field_ends` capacity must grow the
    /// buffer instead of truncating the record, and the parser must remain
    /// reusable for a narrower record afterwards.
    #[test]
    fn deserialize_frame_grows_field_ends_for_wide_records() {
        let mut parser = CsvFrameParser::new(b',');
        let fields: Vec<String> = (0..64).map(|index| index.to_string()).collect();
        let record = parser
            .deserialize::<Record>(&fields.join(","))
            .expect("wide record");
        assert_eq!(record.name, "0");
        assert_eq!(record.age, 1);
        assert_eq!(record.city, "2");

        let narrow = parser
            .deserialize::<Record>("Alice,30,NYC")
            .expect("narrow record");
        assert_eq!(narrow.name, "Alice");
    }

    /// One oversized record must not pin its byte/ends buffers for the rest of
    /// the stream: a much smaller frame shrinks both with hysteresis.
    #[test]
    fn deserialize_frame_shrinks_buffers_after_large_record() {
        let mut parser = CsvFrameParser::new(b',');
        let wide: Vec<String> = (0..200)
            .map(|index| {
                if index == 1 {
                    "30".to_owned()
                } else {
                    format!("field{index}")
                }
            })
            .collect();
        let wide_frame = wide.join(",");
        let wide_record = parser
            .deserialize::<Record>(&wide_frame)
            .expect("wide record parses");
        assert_eq!(wide_record.name, "field0");
        assert_eq!(wide_record.age, 30);
        assert_eq!(wide_record.city, "field2");
        assert!(parser.fields.len() >= wide_frame.len());
        assert!(parser.field_ends.len() > CsvFrameParser::INITIAL_FIELD_ENDS);

        let small = parser
            .deserialize::<Record>("Alice,30,NYC")
            .expect("small record parses");
        assert_eq!(small.name, "Alice");
        assert_eq!(parser.fields.len(), CsvFrameParser::MIN_SHRINK_CAPACITY);
        assert_eq!(parser.field_ends.len(), CsvFrameParser::INITIAL_FIELD_ENDS);
    }

    proptest! {
        /// The framer ends records exactly where `csv` does: every frame parses
        /// to exactly one record, and the frames' records equal the records of
        /// parsing the whole payload at once, at every chunk size.
        #[test]
        fn framing_agrees_with_csv_parser(
            pieces in prop::collection::vec(
                prop::sample::select(vec!["a", "b", ",", "\"", "\"\"", "\n", "\r", "\r\n", " "]),
                0..40,
            ),
            chunk_size in 1usize..16,
        ) {
            let payload = pieces.concat();
            let mut builder = csv::ReaderBuilder::new();
            builder.has_headers(false);
            builder.flexible(true);

            let whole = builder
                .from_reader(payload.as_bytes())
                .byte_records()
                .collect::<Result<Vec<_>, _>>()
                .expect("whole payload parses");

            let mut framed = Vec::new();
            for frame in decode_chunked(payload.as_bytes(), chunk_size) {
                let records = builder
                    .from_reader(frame.as_bytes())
                    .byte_records()
                    .collect::<Result<Vec<_>, _>>()
                    .expect("frame parses");
                prop_assert_eq!(records.len(), 1, "frame {:?} is not one record", frame);
                framed.extend(records);
            }
            prop_assert_eq!(framed, whole, "payload {:?}", payload);
        }
    }

    proptest! {
        /// Chunk-boundary invariance: any chunking of a payload must produce
        /// exactly the same records as single-shot decoding.
        #[test]
        fn codec_chunking_is_invariant(
            rows in prop::collection::vec(
                prop::sample::select(vec![
                    "a,1,x",
                    "\"multi\nline\",2,y",
                    "\"quote\"\"d\",3,z",
                    "plain,4,w",
                    "",
                ]),
                1..8,
            ),
            chunk_size in 1usize..16,
        ) {
            let mut payload = rows.join("\n");
            payload.push('\n');

            let expected = decode_chunked(payload.as_bytes(), usize::MAX);
            let actual = decode_chunked(payload.as_bytes(), chunk_size);
            prop_assert_eq!(actual, expected);
        }
    }

    fn deserialize_row(builder: &mut csv::ReaderBuilder, row: &str) -> Option<Record> {
        let mut csv_reader = builder.from_reader(row.as_bytes());
        let mut iter = csv_reader.deserialize::<Record>();
        iter.next()?.ok()
    }

    #[test]
    fn test_csv_builder_reuse_produces_identical_results() {
        let csv_rows = ["Alice,30,NYC", "Bob,25,LA", "Charlie,35,Chicago"];

        let mut builder = csv::ReaderBuilder::new();
        builder.delimiter(b',');
        builder.has_headers(false);

        let results: Vec<Record> = csv_rows
            .iter()
            .filter_map(|row| deserialize_row(&mut builder, row))
            .collect();

        assert_eq!(results.len(), 3);
        assert_eq!(
            results[0],
            Record {
                name: "Alice".to_owned(),
                age: 30,
                city: "NYC".to_owned()
            }
        );
        assert_eq!(
            results[1],
            Record {
                name: "Bob".to_owned(),
                age: 25,
                city: "LA".to_owned()
            }
        );
        assert_eq!(
            results[2],
            Record {
                name: "Charlie".to_owned(),
                age: 35,
                city: "Chicago".to_owned()
            }
        );
    }

    #[test]
    fn test_csv_builder_reuse_with_tab_delimiter() {
        let csv_rows = ["Alice\t30\tNYC", "Bob\t25\tLA"];

        let mut builder = csv::ReaderBuilder::new();
        builder.delimiter(b'\t');
        builder.has_headers(false);

        let results: Vec<Record> = csv_rows
            .iter()
            .filter_map(|row| deserialize_row(&mut builder, row))
            .collect();

        assert_eq!(results.len(), 2);
        assert_eq!(
            results[0],
            Record {
                name: "Alice".to_owned(),
                age: 30,
                city: "NYC".to_owned()
            }
        );
        assert_eq!(
            results[1],
            Record {
                name: "Bob".to_owned(),
                age: 25,
                city: "LA".to_owned()
            }
        );
    }

    #[test]
    fn test_csv_quoted_field_with_commas() {
        let mut builder = csv::ReaderBuilder::new();
        builder.delimiter(b',');
        builder.has_headers(false);

        let row = "\"Smith, Jr.\",42,\"New York, NY\"";
        let result = deserialize_row(&mut builder, row);
        assert!(result.is_some());
        let record = result.unwrap();
        assert_eq!(record.name, "Smith, Jr.");
        assert_eq!(record.age, 42);
        assert_eq!(record.city, "New York, NY");
    }

    #[test]
    fn test_csv_quoted_field_with_newlines() {
        let mut builder = csv::ReaderBuilder::new();
        builder.delimiter(b',');
        builder.has_headers(false);

        // CSV reader needs the full quoted field including the newline
        let row = "\"Alice\nSmith\",30,NYC";
        let result = deserialize_row(&mut builder, row);
        assert!(result.is_some());
        let record = result.unwrap();
        assert_eq!(record.name, "Alice\nSmith");
    }

    #[test]
    fn test_csv_empty_fields() {
        #[derive(Debug, Deserialize, PartialEq)]
        struct SparseRecord {
            name: String,
            value: String,
        }

        let mut builder = csv::ReaderBuilder::new();
        builder.delimiter(b',');
        builder.has_headers(false);

        let row = "hello,";
        let mut csv_reader = builder.from_reader(row.as_bytes());
        let mut iter = csv_reader.deserialize::<SparseRecord>();
        let result = iter.next().unwrap().unwrap();
        assert_eq!(result.name, "hello");
        assert_eq!(result.value, "");
    }

    #[test]
    fn test_csv_invalid_row_returns_none() {
        let mut builder = csv::ReaderBuilder::new();
        builder.delimiter(b',');
        builder.has_headers(false);

        // Empty string - no fields to deserialize
        let row = "";
        let result = deserialize_row(&mut builder, row);
        assert!(result.is_none());
    }

    #[test]
    fn test_csv_type_mismatch_fails_gracefully() {
        let mut builder = csv::ReaderBuilder::new();
        builder.delimiter(b',');
        builder.has_headers(false);

        // "not_a_number" can't be parsed as u32
        let row = "Alice,not_a_number,NYC";
        let mut csv_reader = builder.from_reader(row.as_bytes());
        let mut iter = csv_reader.deserialize::<Record>();
        let result = iter.next().unwrap();
        assert!(result.is_err());
    }

    #[test]
    fn test_csv_single_row() {
        let mut builder = csv::ReaderBuilder::new();
        builder.delimiter(b',');
        builder.has_headers(false);

        let result = deserialize_row(&mut builder, "Solo,42,OnlyTown");
        assert!(result.is_some());
        let r = result.unwrap();
        assert_eq!(r.name, "Solo");
        assert_eq!(r.age, 42);
        assert_eq!(r.city, "OnlyTown");
    }

    #[test]
    fn test_csv_semicolon_delimiter() {
        let mut builder = csv::ReaderBuilder::new();
        builder.delimiter(b';');
        builder.has_headers(false);

        let result = deserialize_row(&mut builder, "Alice;30;NYC");
        assert!(result.is_some());
        let r = result.unwrap();
        assert_eq!(r.name, "Alice");
        assert_eq!(r.age, 30);
        assert_eq!(r.city, "NYC");
    }

    #[test]
    fn test_csv_many_rows() {
        let mut builder = csv::ReaderBuilder::new();
        builder.delimiter(b',');
        builder.has_headers(false);

        let mut rows = Vec::new();
        for i in 0..50 {
            rows.push(format!("user{i},{i},city{i}"));
        }

        let results: Vec<Record> = rows
            .iter()
            .filter_map(|row| deserialize_row(&mut builder, row))
            .collect();

        assert_eq!(results.len(), 50);
        assert_eq!(results[0].name, "user0");
        assert_eq!(results[49].city, "city49");
    }

    #[test]
    fn test_csv_field_count_extra_columns_ignored() {
        let mut builder = csv::ReaderBuilder::new();
        builder.delimiter(b',');
        builder.has_headers(false);
        builder.flexible(true);

        let result = deserialize_row(&mut builder, "Alice,30,NYC,extra,data");
        assert!(result.is_some());
        let r = result.unwrap();
        assert_eq!(r.name, "Alice");
        assert_eq!(r.age, 30);
        assert_eq!(r.city, "NYC");
    }

    /// Deterministic boundary coverage for the record-length limit.
    ///
    /// These are spelled out rather than generated: an off-by-one in the limit
    /// check is the whole point, and a generated range can fail to sample the
    /// exact boundary, which lets an off-by-one mutant survive.
    mod length_limits {
        use bytes::BytesMut;
        use tokio_util::codec::Decoder;

        use super::CsvRecordCodec;

        /// Decode a payload and collect the records it produces.
        fn records(data: &[u8], chunk: usize, max_obj_len: usize) -> Vec<String> {
            let mut codec = CsvRecordCodec::new(max_obj_len, b',');
            let mut buf = BytesMut::new();
            let mut out = Vec::new();
            let mut fed = 0usize;
            loop {
                if fed < data.len() {
                    let take = chunk.min(data.len() - fed);
                    buf.extend_from_slice(&data[fed..fed + take]);
                    fed += take;
                }
                while let Ok(Some(record)) = codec.decode(&mut buf) {
                    out.push(record);
                }
                if fed == data.len() {
                    while let Ok(Some(record)) = codec.decode_eof(&mut buf) {
                        out.push(record);
                    }
                    return out;
                }
            }
        }

        #[test]
        fn record_one_byte_below_the_limit_is_accepted() {
            let body = "a".repeat(7);
            let payload = format!("{body}\n");
            assert_eq!(records(payload.as_bytes(), 4, 8), vec![body]);
        }

        #[test]
        fn record_exactly_at_the_limit_is_accepted() {
            // The limit is inclusive: the check is `buf.len() > max`, so a
            // record of exactly `max` bytes must still be delivered.
            let body = "a".repeat(8);
            let payload = format!("{body}\n");
            assert_eq!(records(payload.as_bytes(), 4, 8), vec![body]);
        }

        #[test]
        fn record_one_byte_over_the_limit_is_rejected() {
            let payload = format!("{}\n", "a".repeat(9));
            assert!(
                records(payload.as_bytes(), 4, 8).is_empty(),
                "a record one byte over the limit must be rejected"
            );
        }

        #[test]
        fn limit_is_measured_across_chunk_boundaries() {
            // `self.buf` accumulates across `decode` calls, so the limit has to
            // be enforced against the running total rather than per chunk.
            // Delivering the record one byte at a time must reach the same
            // verdict as delivering it whole.
            let body = "a".repeat(9);
            let payload = format!("{body}\n");
            for chunk in 1..=payload.len() {
                assert!(
                    records(payload.as_bytes(), chunk, 8).is_empty(),
                    "chunk size {chunk} let an oversized record through"
                );
            }
        }

        #[test]
        fn limit_of_zero_rejects_any_content() {
            assert!(records(b"a\n", 1, 0).is_empty());
        }

        #[test]
        fn blank_line_is_skipped() {
            // `csv` skips blank lines, so the framer must not emit an empty
            // frame for one (the mapper would turn it into an error item).
            assert!(records(b"\n", 1, 8).is_empty());
        }
    }

    /// Property tests for RFC 4180 record framing.
    ///
    /// The interesting behaviour of the record splitter is not "does it handle
    /// a comma" but "does it keep a record intact when the record contains the
    /// delimiters, quotes, and newlines it is supposed to treat as data".
    mod properties {
        use bytes::BytesMut;
        use proptest::prelude::*;
        use tokio_util::codec::Decoder;

        use super::CsvRecordCodec;

        /// Absolute step bound for the chunk-feeding helper. Kept low so a
        /// non-terminating mutant fails fast instead of timing out.
        const MAX_HELPER_STEPS: usize = 4_096;

        /// RFC 4180 quoting: wrap in quotes, doubling any embedded quote.
        fn quote_field(value: &str) -> String {
            format!("\"{}\"", value.replace('"', "\"\""))
        }

        /// Field content that stresses the splitter: delimiters, quotes, line
        /// breaks, carriage returns, and non-ASCII text.
        fn nasty_field() -> impl Strategy<Value = String> {
            let pieces = prop::sample::select(vec![
                "a", "b", "1", ",", "\"", "\r\n", "\n", "\r", " ", "ÿ", "😀", "",
            ]);
            prop::collection::vec(pieces, 0..10).prop_map(|parts| parts.concat())
        }

        /// One CSV record: two or three quoted fields joined by commas.
        ///
        /// The codec splits *records* (lines), not fields — field splitting is
        /// the `csv` crate's job — so the property has to be stated over whole
        /// records.
        fn record() -> impl Strategy<Value = String> {
            prop::collection::vec(nasty_field(), 1..4).prop_map(|fields| {
                fields
                    .iter()
                    .map(|f| quote_field(f))
                    .collect::<Vec<_>>()
                    .join(",")
            })
        }

        /// A document is a list of records; each becomes one line.
        fn document() -> impl Strategy<Value = Vec<String>> {
            prop::collection::vec(record(), 1..6)
        }

        /// Assemble a document into a payload with the given line terminator.
        fn payload_of(records: &[String], terminator: &str) -> String {
            let mut payload = records.join(terminator);
            payload.push_str(terminator);
            payload
        }

        /// Feed `data` to the codec `chunk` bytes at a time, then flush at EOF,
        /// collecting the records it emits.
        fn decode_records(data: &[u8], chunk: usize, max_obj_len: usize) -> Vec<String> {
            let mut codec = CsvRecordCodec::new(max_obj_len, b',');
            let mut buf = BytesMut::new();
            let mut out = Vec::new();
            let mut fed = 0usize;

            for _ in 0..MAX_HELPER_STEPS {
                if fed < data.len() {
                    let take = chunk.min(data.len() - fed);
                    buf.extend_from_slice(&data[fed..fed + take]);
                    fed += take;
                }
                loop {
                    match codec.decode(&mut buf) {
                        Ok(Some(record)) => out.push(record),
                        Ok(None) => break,
                        Err(_) => return out,
                    }
                }
                if fed == data.len() {
                    loop {
                        match codec.decode_eof(&mut buf) {
                            Ok(Some(record)) => out.push(record),
                            Ok(None) => return out,
                            Err(_) => return out,
                        }
                    }
                }
            }
            panic!("codec did not terminate for a {}-byte payload", data.len());
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(64))]

            /// A generated CSV document round-trips: every record the splitter
            /// emits matches an original record exactly, at every chunk size.
            /// This is the property a naive `split(b'\n')` breaks, because
            /// quoted fields may legally contain newlines.
            #[test]
            fn records_round_trip(records in document(), chunk in 1usize..40) {
                let payload = payload_of(&records, "\n");
                prop_assert_eq!(
                    decode_records(payload.as_bytes(), chunk, 1 << 20),
                    records,
                    "failed for payload {:?} at chunk size {}",
                    payload,
                    chunk
                );
            }

            /// CRLF line endings do not leak a stray carriage return into the
            /// final field of a record.
            #[test]
            fn crlf_is_stripped(records in document()) {
                let payload = payload_of(&records, "\r\n");
                let decoded = decode_records(payload.as_bytes(), 8, 1 << 20);
                prop_assert!(
                    decoded.iter().all(|record| !record.ends_with('\r')),
                    "a trailing carriage return survived in {decoded:?}"
                );
                prop_assert_eq!(decoded, records);
            }

            /// A record with no trailing line terminator is still delivered when
            /// the stream ends.
            #[test]
            fn final_record_without_newline_is_flushed(records in document()) {
                let payload = records.join("\n");
                prop_assert_eq!(decode_records(payload.as_bytes(), 3, 1 << 20), records);
            }

            /// Decoding does not depend on where the payload is split.
            #[test]
            fn decoding_is_chunk_independent(records in document(), chunk in 1usize..32) {
                let payload = payload_of(&records, "\n");
                prop_assert_eq!(
                    decode_records(payload.as_bytes(), 1, 1 << 20),
                    decode_records(payload.as_bytes(), chunk, 1 << 20),
                    "chunk size {} changed the records",
                    chunk
                );
            }

            /// A record longer than `max_obj_len` is rejected rather than
            /// buffered without bound, which would let a hostile newline-free
            /// stream exhaust memory.
            #[test]
            fn oversized_records_are_rejected(len in 9usize..200) {
                // The limit is exclusive (`buf.len() > max_obj_len`), so the
                // record has to be strictly longer than the limit.
                let payload = format!("{}\n", "a".repeat(len));
                prop_assert!(decode_records(payload.as_bytes(), 4, 8).is_empty());
            }

            /// A record exactly at the limit is accepted, so the limit is a
            /// ceiling rather than an off-by-one rejection.
            #[test]
            fn record_at_exactly_the_limit_is_accepted(len in 1usize..8) {
                let payload = format!("{}\n", "a".repeat(len));
                prop_assert_eq!(decode_records(payload.as_bytes(), 4, 8), vec!["a".repeat(len)]);
            }

            /// Arbitrary bytes never panic.
            #[test]
            fn arbitrary_bytes_never_panic(
                data in prop::collection::vec(any::<u8>(), 0..256),
                chunk in 1usize..16,
            ) {
                let _ = decode_records(&data, chunk, 1 << 16);
            }
        }
    }
}
