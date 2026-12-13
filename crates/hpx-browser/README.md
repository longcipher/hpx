# hpx-browser

Headless browser engine built on `hpx`: HTML/CSS parsing, DOM, layout, an
optional V8/Deno JavaScript runtime, challenge detection, CDP server/client
support, canvas rendering, and parallel scraping.

This is an ecosystem crate. It is not a dependency of the core `hpx` client;
enable only the features you need (`cdp`, `v8`, `canvas`, `workers`, ...) to
keep compile time and binary size down.
