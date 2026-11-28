#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(selector) = std::str::from_utf8(data) else {
        return;
    };
    let dom = hpx_browser::html_parser::parse_html(
        "<html><body><div id='a' class='b'><span data-x='1'>text</span></div></body></html>",
    );
    let _ = dom.query_selector(dom.document(), selector);
    let _ = dom.query_selector_all(dom.document(), selector);
    let _ = dom.matches_selector(dom.document(), selector);
});
