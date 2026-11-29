//! `rustiphy bench`: tokens an agent reads with and without rustiphy.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::time::Instant;

use anyhow::Result;
use petgraph::Direction;
use rayon::prelude::*;
use rustiphy_compact::dsl::{self, Header, Summaries};
use rustiphy_compact::{SliceQuery, count_tokens, skeletonize_file, slice_subgraph};
use rustiphy_core::NodeKind;
use rustiphy_core::scan::{read_source, source_files};

use crate::index::{self, repo_name, repo_root};

const LARGEST_FILES: usize = 10;
const HUBS: usize = 10;

struct Row {
    label: String,
    before: usize,
    after: Option<usize>,
}

pub fn run(path: &Path) -> Result<()> {
    let started = Instant::now();
    let root = repo_root(path)?;
    let repo = repo_name(&root);
    let (g, _) = index::load(&root)?;
    let (files, _) = source_files(&root)?;

    let sources: Vec<(String, String)> = files
        .par_iter()
        .filter_map(|f| Some((f.rel.clone(), read_source(&f.abs).ok()?)))
        .collect();
    let file_tokens: HashMap<&str, usize> = sources
        .par_iter()
        .map(|(rel, src)| (rel.as_str(), count_tokens(src)))
        .collect();
    let raw_total: usize = file_tokens.values().sum();

    let all: Vec<_> = g.nodes_by_id().collect();
    let header = Header {
        repo: &repo,
        total_nodes: all.len(),
        budget: None,
        truncated: 0,
    };
    let full_dsl = count_tokens(&dsl::render(&g, &all, &header, &Summaries::default()));
    let full_json = count_tokens(&dsl::render_json(&g, &all));

    let mut by_size: Vec<&(String, String)> = sources.iter().collect();
    by_size.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(&b.0)));
    let skeletons: Vec<(usize, usize)> = by_size
        .into_par_iter()
        .take(LARGEST_FILES)
        .filter_map(|(rel, src)| {
            let lang = rustiphy_core::Lang::from_path(Path::new(rel))?;
            let r = skeletonize_file(src, lang, &[]).ok()?;
            Some((r.original_tokens, r.skeleton_tokens))
        })
        .collect();

    let graph = g.graph();
    let mut hubs: Vec<_> = all
        .iter()
        .copied()
        .filter(|&i| graph[i].kind != NodeKind::File)
        .collect();
    let degree = |i| {
        graph.edges_directed(i, Direction::Incoming).count()
            + graph.edges_directed(i, Direction::Outgoing).count()
    };
    hubs.sort_by(|&a, &b| {
        degree(b)
            .cmp(&degree(a))
            .then(graph[a].id.cmp(&graph[b].id))
    });
    let queries: Vec<(usize, usize)> = hubs
        .iter()
        .take(HUBS)
        .map(|&hub| {
            let r = slice_subgraph(
                &g,
                &SliceQuery {
                    seeds: vec![graph[hub].id.clone()],
                    repo: repo.clone(),
                    ..SliceQuery::default()
                },
            );
            // Baseline: an agent opening every file the slice touches.
            let touched: BTreeSet<&str> = r.nodes.iter().map(|&i| graph[i].path.as_str()).collect();
            let read: usize = touched.iter().filter_map(|p| file_tokens.get(p)).sum();
            (read, r.tokens)
        })
        .collect();

    let rows = [
        Row {
            label: format!("raw sources ({} files)", files.len()),
            before: raw_total,
            after: None,
        },
        Row {
            label: "full graph: JSON -> DSL".to_owned(),
            before: full_json,
            after: Some(full_dsl),
        },
        Row {
            label: format!("skeleton, avg of {} largest files", skeletons.len()),
            before: average(skeletons.iter().map(|s| s.0)),
            after: Some(average(skeletons.iter().map(|s| s.1))),
        },
        Row {
            label: format!("query d=2 b=1500, avg of {} hubs", queries.len()),
            before: average(queries.iter().map(|q| q.0)),
            after: Some(average(queries.iter().map(|q| q.1))),
        },
    ];
    println!(
        "rustiphy bench: {repo} ({} files, {} nodes, {} edges), o200k tokens",
        files.len(),
        graph.node_count(),
        graph.edge_count()
    );
    print_table(&rows);
    println!("done in {:.1} s", started.elapsed().as_secs_f64());
    Ok(())
}

fn average(values: impl Iterator<Item = usize>) -> usize {
    let (sum, n) = values.fold((0, 0), |(s, n), v| (s + v, n + 1));
    sum.checked_div(n).unwrap_or(0)
}

fn print_table(rows: &[Row]) {
    let rule = format!(
        "+{}+{}+{}+{}+",
        "-".repeat(36),
        "-".repeat(12),
        "-".repeat(12),
        "-".repeat(9)
    );
    println!("{rule}");
    println!(
        "| {:<34} | {:>10} | {:>10} | {:>7} |",
        "measure", "baseline", "rustiphy", "saved"
    );
    println!("{rule}");
    for r in rows {
        let (after, saved) = match r.after {
            Some(a) if r.before > 0 => (
                a.to_string(),
                format!("{:.1}%", (1.0 - a as f64 / r.before as f64) * 100.0),
            ),
            Some(a) => (a.to_string(), "-".to_owned()),
            None => ("-".to_owned(), "-".to_owned()),
        };
        println!(
            "| {:<34} | {:>10} | {:>10} | {:>7} |",
            r.label, r.before, after, saved
        );
    }
    println!("{rule}");
}
