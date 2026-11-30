//! Prints the decoded listing of a shader: word index, words, and LLVM-style text.
//! usage: cargo run -p gfx10-translate --example listing -- <shader>
use gfx10_translate::container::code_words;
use gfx10_translate::decode::decode_one;

fn main() {
    let path = std::env::args().nth(1).expect("usage: listing <shader>");
    let words = code_words(&std::fs::read(&path).expect("read")).expect("container");
    let mut at = 0;
    while at < words.len() {
        match decode_one(&words, at) {
            Ok(inst) => {
                let hex: Vec<String> = inst.words.iter().map(|w| format!("{w:08x}")).collect();
                println!("{at:5} {:<26} {inst}", hex.join(" "));
                at += inst.words.len();
                if inst.name == "s_endpgm" {
                    break;
                }
            }
            Err(e) => {
                println!("{at:5} {:08x} error: {e}", words[at]);
                break;
            }
        }
    }
}
