use std::io::Cursor;

use crate::qpack::{
    Decoded, DecoderError, EncoderError, Error, HeaderField, decoder::Decoder,
    dynamic::DynamicTable, encoder::Encoder, parse_error::ParseError, prefix_int, prefix_string,
};

pub mod helpers {
    use crate::qpack::{HeaderField, dynamic::DynamicTable};

    pub const TABLE_SIZE: usize = 4096;

    pub fn build_table() -> DynamicTable {
        let mut table = DynamicTable::new();
        table.set_max_size(TABLE_SIZE).unwrap();
        table.set_max_blocked(100).unwrap();
        table
    }

    pub fn build_table_with_size(n_field: usize) -> DynamicTable {
        let mut table = DynamicTable::new();
        table.set_max_size(TABLE_SIZE).unwrap();
        table.set_max_blocked(100).unwrap();

        for i in 0..n_field {
            table
                .put(HeaderField::new(format!("foo{}", i + 1), "bar"))
                .unwrap();
        }

        table
    }
}

#[test]
fn codec_basic_get() {
    let mut encoder = Encoder::default();
    let mut decoder = Decoder::from(DynamicTable::new());

    let mut block_buf = vec![];
    let mut enc_buf = vec![];
    let mut dec_buf = vec![];

    let header = vec![
        HeaderField::new(":method", "GET"),
        HeaderField::new(":path", "/"),
        HeaderField::new("foo", "bar"),
    ];

    encoder
        .encode(42, &mut block_buf, &mut enc_buf, header.clone())
        .unwrap();

    let mut enc_cur = Cursor::new(&mut enc_buf);
    decoder.on_encoder_recv(&mut enc_cur, &mut dec_buf).unwrap();

    let mut block_cur = Cursor::new(&mut block_buf);
    let Decoded { fields, .. } = decoder.decode_header(&mut block_cur).unwrap();
    assert_eq!(fields, header);

    let mut dec_cur = Cursor::new(&mut dec_buf);
    encoder.on_decoder_recv(&mut dec_cur).unwrap();
}

const TABLE_SIZE: usize = 4096;
#[test]
fn blocked_header() {
    let mut enc_table = DynamicTable::new();
    enc_table.set_max_size(TABLE_SIZE).unwrap();
    enc_table.set_max_blocked(100).unwrap();
    let mut encoder = Encoder::from(enc_table);
    let mut dec_table = DynamicTable::new();
    dec_table.set_max_size(TABLE_SIZE).unwrap();
    dec_table.set_max_blocked(100).unwrap();
    let decoder = Decoder::from(dec_table);

    let mut block_buf = vec![];
    let mut enc_buf = vec![];

    encoder
        .encode(
            42,
            &mut block_buf,
            &mut enc_buf,
            &[HeaderField::new("foo", "bar")],
        )
        .unwrap();

    let mut block_cur = Cursor::new(&mut block_buf);
    assert_eq!(
        decoder.decode_header(&mut block_cur),
        Err(DecoderError::MissingRefs(1))
    );
}

#[test]
fn codec_table_size_0() {
    let mut enc_table = DynamicTable::new();
    let mut dec_table = DynamicTable::new();

    let mut block_buf = vec![];
    let mut enc_buf = vec![];
    let mut dec_buf = vec![];

    let header = vec![
        HeaderField::new(":method", "GET"),
        HeaderField::new(":path", "/"),
        HeaderField::new("foo", "bar"),
    ];

    dec_table.set_max_size(0).unwrap();
    enc_table.set_max_size(0).unwrap();

    let mut encoder = Encoder::from(enc_table);
    let mut decoder = Decoder::from(dec_table);

    encoder
        .encode(42, &mut block_buf, &mut enc_buf, header.clone())
        .unwrap();

    let mut enc_cur = Cursor::new(&mut enc_buf);
    decoder.on_encoder_recv(&mut enc_cur, &mut dec_buf).unwrap();

    let mut block_cur = Cursor::new(&mut block_buf);
    let Decoded { fields, .. } = decoder.decode_header(&mut block_cur).unwrap();
    assert_eq!(fields, header);

    let mut dec_cur = Cursor::new(&mut dec_buf);
    encoder.on_decoder_recv(&mut dec_cur).unwrap();
}

#[test]
fn codec_table_full() {
    let mut enc_table = DynamicTable::new();
    let mut dec_table = DynamicTable::new();

    let mut block_buf = vec![];
    let mut enc_buf = vec![];
    let mut dec_buf = vec![];

    let header = vec![
        HeaderField::new("foo", "bar"),
        HeaderField::new("foo1", "bar1"),
    ];

    dec_table.set_max_size(42).unwrap();
    enc_table.set_max_size(42).unwrap();

    let mut encoder = Encoder::from(enc_table);
    let mut decoder = Decoder::from(dec_table);

    encoder
        .encode(42, &mut block_buf, &mut enc_buf, header.clone())
        .unwrap();

    let mut enc_cur = Cursor::new(&mut enc_buf);
    let mut block_cur = Cursor::new(&mut block_buf);

    decoder.on_encoder_recv(&mut enc_cur, &mut dec_buf).unwrap();
    let Decoded { fields, .. } = decoder.decode_header(&mut block_cur).unwrap();
    assert_eq!(fields, header);

    let mut dec_cur = Cursor::new(&mut dec_buf);
    encoder.on_decoder_recv(&mut dec_cur).unwrap();
}

#[test]
fn trailer_field_section_uses_dynamic_table() {
    let mut encoder = Encoder::default();
    encoder.set_max_size(4096).unwrap();
    encoder.set_max_blocked(100).unwrap();

    let mut trailers = http::HeaderMap::new();
    trailers.insert(
        "x-hpx-response-trailer",
        http::HeaderValue::from_static("value"),
    );
    let header = crate::proto::headers::Header::trailer(trailers);

    let mut block = Vec::new();
    let mut enc_buf = Vec::new();
    let (required, _) = encoder.encode(0, &mut block, &mut enc_buf, header).unwrap();
    assert!(required > 0);
    assert!(!enc_buf.is_empty());

    let mut decoder = Decoder::default();
    decoder.set_max_size(4096).unwrap();
    decoder.set_max_blocked(100).unwrap();

    let mut input = &block[..];
    assert!(matches!(
        decoder.decode_header(&mut input),
        Err(DecoderError::MissingRefs(_))
    ));

    let mut ack = Vec::new();
    decoder
        .on_encoder_recv(&mut &enc_buf[..], &mut ack)
        .unwrap();

    let mut input = &block[..];
    let decoded = decoder.decode_header(&mut input).unwrap();
    assert_eq!(decoded.fields.len(), 1);
    assert_eq!(&decoded.fields[0].name[..], b"x-hpx-response-trailer");
    assert_eq!(&decoded.fields[0].value[..], b"value");
}

#[test]
fn dynamic_table_round_trip_waits_for_encoder_instructions() {
    let mut encoder = Encoder::default();
    encoder.set_max_size(4096).unwrap();
    encoder.set_max_blocked(100).unwrap();

    let fields = vec![HeaderField::new("x-dynamic", "value")];
    let mut block = Vec::new();
    let mut enc_buf = Vec::new();
    let (required, _) = encoder
        .encode(0, &mut block, &mut enc_buf, fields.iter())
        .unwrap();
    assert!(required > 0);
    assert!(!enc_buf.is_empty());

    let mut decoder = Decoder::default();
    decoder.set_max_size(4096).unwrap();
    decoder.set_max_blocked(100).unwrap();

    // The block references an entry the decoder has not seen yet.
    let mut input = &block[..];
    assert!(matches!(
        decoder.decode_header(&mut input),
        Err(DecoderError::MissingRefs(_))
    ));

    let mut ack = Vec::new();
    decoder
        .on_encoder_recv(&mut &enc_buf[..], &mut ack)
        .unwrap();

    let mut input = &block[..];
    let decoded = decoder.decode_header(&mut input).unwrap();
    assert_eq!(decoded.fields, fields);
}

#[test]
fn error_display_wraps_encoder_and_decoder_errors() {
    assert_eq!(
        Error::Encoder(EncoderError::UnknownDecoderInstruction(7)).to_string(),
        "Encoder got unkown decoder instruction: 7"
    );
    assert_eq!(
        Error::Decoder(DecoderError::UnexpectedEnd).to_string(),
        "Decoder unexpected end"
    );
}

#[test]
fn parse_error_converts_prefix_errors() {
    let integer: ParseError = prefix_int::Error::Overflow.into();
    assert!(matches!(
        integer,
        ParseError::Integer(prefix_int::Error::Overflow)
    ));

    let string: ParseError = prefix_string::Error::UnexpectedEnd.into();
    assert!(matches!(
        string,
        ParseError::String(prefix_string::Error::UnexpectedEnd)
    ));
}
