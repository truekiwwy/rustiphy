use rustiphy_core::{CodeGraph, Lang, extract};

/// 50 nodes: 5 files of 9 functions, each calling a sibling and the next file.
pub(crate) fn fixture() -> CodeGraph {
    let files: Vec<_> = (0..5)
        .map(|f| {
            let next = (f + 1) % 5;
            let src: String = (0..9)
                .map(|i| {
                    format!(
                        "pub fn handle_request_{f}_{i}(input: &str, limit: usize) -> Result<Response, Error> {{ handle_request_{f}_{}(input, limit); crate::module_{next}::handle_request_{next}_0(input, limit) }}\n",
                        (i + 1) % 9
                    )
                })
                .collect();
            extract(&format!("src/services/module_{f}.rs"), Lang::RUST, &src).unwrap()
        })
        .collect();
    CodeGraph::build(&files)
}

/// One function in a file whose name has a column separator and a line break in it.
pub(crate) fn fixture_with_awkward_paths() -> CodeGraph {
    let pipe = extract("a|b.rs", Lang::RUST, "pub fn f() {}\n").unwrap();
    let newline = extract("c\nd.rs", Lang::RUST, "pub fn g() {}\n").unwrap();
    CodeGraph::build(&[pipe, newline])
}
