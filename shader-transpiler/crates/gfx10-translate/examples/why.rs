//! Prints why each given shader does not translate, with the instruction words involved.
//! usage: cargo run -p gfx10-translate --example why -- <VS|PS> <shader>...
use gfx10_translate::container::code_words;
use gfx10_translate::decode::{DecodeError, decode};
use gfx10_translate::translate::{Stage, Translator};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let stage = if args.first().map(String::as_str) == Some("VS") {
        Stage::Vertex
    } else {
        Stage::Pixel
    };
    for path in &args[1..] {
        let Ok(blob) = std::fs::read(path) else {
            continue;
        };
        let words = match code_words(&blob) {
            Ok(w) => w,
            Err(e) => {
                println!("{path}: {e}");
                continue;
            }
        };
        match decode(&words) {
            Err(e) => {
                let at = match e {
                    DecodeError::UnknownOpcode { at, .. }
                    | DecodeError::UnknownEncoding { at, .. }
                    | DecodeError::Truncated { at } => at,
                    DecodeError::NoEndProgram => 0,
                };
                let around: Vec<String> = words
                    .iter()
                    .skip(at)
                    .take(3)
                    .map(|w| format!("{w:08x}"))
                    .collect();
                println!("{path}: {e}: {}", around.join(" "));
            }
            Ok(insts) => {
                if let Err(e) = Translator::new(stage).run(&insts) {
                    println!("{path}: {e}");
                }
            }
        }
    }
}
