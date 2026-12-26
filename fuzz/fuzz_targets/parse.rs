//! The Dockerfile lexer and parser: any text parses or is refused with a line of the file, in bounded time.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|text: &str| {
    let lines = text.split_inclusive('\n').count().max(1);
    match potter_dockerfile::parse(text) {
        Ok(df) => {
            assert!(!df.instructions.is_empty());
            let mut last = 0;
            for i in &df.instructions {
                assert!(i.line > last && i.line <= lines, "line {} after {last} of {lines}", i.line);
                last = i.line;
            }
        }
        Err(e) => assert!((1..=lines).contains(&e.line), "{e}"),
    }
});
