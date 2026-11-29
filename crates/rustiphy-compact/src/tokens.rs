use std::sync::OnceLock;

use tiktoken_rs::CoreBPE;

static BPE: OnceLock<CoreBPE> = OnceLock::new();

fn bpe() -> &'static CoreBPE {
    BPE.get_or_init(|| {
        tiktoken_rs::o200k_base()
            .or_else(|_| tiktoken_rs::cl100k_base())
            .expect("tiktoken vocabularies are bundled in the crate")
    })
}

/// Exact token count with the o200k vocabulary (GPT-4o family), close to
/// what current agents pay. The vocabulary loads once per process.
pub fn count_tokens(text: &str) -> usize {
    bpe().encode_ordinary(text).len()
}

/// Rough count for hot loops: about four bytes per token on code.
pub fn estimate_tokens_fast(text: &str) -> usize {
    text.len().div_ceil(4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_are_plausible() {
        assert_eq!(count_tokens(""), 0);
        let code = "pub fn verify_token(t: &str) -> Result<Claims, Error> { todo!() }";
        let exact = count_tokens(code);
        assert!((10..30).contains(&exact), "{exact}");
        assert_eq!(estimate_tokens_fast("abcdefgh"), 2);
        assert_eq!(estimate_tokens_fast("abcdefghi"), 3);
    }
}
