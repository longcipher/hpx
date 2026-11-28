#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(html) = std::str::from_utf8(data) {
        let dom = hpx_browser::html_parser::parse_html(html);
        // Serialization walks the whole tree and catches cyclic/pathological
        // mutations introduced by the parser.
        let _ = dom.serialize_html(dom.document());
    }
});
