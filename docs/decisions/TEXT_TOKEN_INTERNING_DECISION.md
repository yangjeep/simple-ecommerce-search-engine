# Decision: intern the ranking tokens

Protocol: [`TEXT_TOKEN_INTERNING_PROTOCOL.md`](../experiments/TEXT_TOKEN_INTERNING_PROTOCOL.md), with Amendment 1.
Raw results: `artifacts/text_token_interning/`. Harness: `crates/issue62-eval/src/bin/text_token_memory.rs`.

## Verdict: KEEP

The per-product word sets that Issue #55 added held about half of native's
anonymous memory at 500k products. Storing each word once and keeping `u32`
word numbers per product removes 48.8% of that memory with identical answers.

| Gate | Bar | Result at 12x | |
|---|---|---|---|
| Correctness | equal digests at both sizes, bit-identical scores in the randomized test | equal, equal | pass |
| Memory | at least 25% less | 48.8% less | pass |
| Summed query time | at most 5% more | 16.1% less | pass |
| Build time | at most 10% more | 7.7% less | pass |

## Results

480 WANDS queries, `execute_ranked`, k = 10, one thread, native only. Median of
three fresh processes per side, sides alternating.

| | 1x before | 1x after | ratio | 12x before | 12x after | ratio |
|---|---|---|---|---|---|---|
| Products | 42,994 | 42,994 | | 515,928 | 515,928 | |
| Anonymous memory after build, MiB | 377.4 | 215.5 | 0.57 | 4,197.4 | 2,149.2 | **0.51** |
| of which the catalog, before the build, MiB | 146.4 | 146.4 | 1.00 | 1,682.1 | 1,682.1 | 1.00 |
| Peak RSS, MiB | 380.7 | 219.0 | 0.58 | 4,201.2 | 2,184.9 | 0.52 |
| Summed query time, s | 21.2 | 15.9 | 0.75 | 337.4 | 283.1 | 0.84 |
| Query P50, ms | 42.3 | 22.2 | 0.53 | 707.0 | 484.2 | 0.68 |
| Query P95, ms | 62.9 | 65.1 | 1.04 | 964.4 | 1,014.3 | 1.05 |
| Query P99, ms | 68.8 | 70.2 | 1.02 | 1,207.3 | 1,213.1 | 1.01 |
| Index build, s | 6.3 | 5.5 | 0.86 | 77.1 | 71.2 | 0.92 |

The memory result agrees with Issue #66, which saw about 4.1 GiB of anonymous
memory for native at this size.

## Reading

- **H0 holds, H1 and H2 do not.** What is left at 12x is mostly the catalog
  itself: 1,682 of 2,149 MiB. The index now adds 467 MiB instead of 2,515.
  The next step for memory is the catalog's strings and attribute maps.
- **The slow queries did not get faster.** P95 and P99 are 1% to 5% higher at
  both sizes. The ranges of the three runs overlap at 12x, so this may be
  noise, but it is no improvement. Why these queries gain nothing was not
  profiled.

## Limits

- 12x repeats the same products and so adds no new words. A real catalog of that
  size has a larger vocabulary. The 1x result has a real one.
- One of the three 12x builds after the change took 112 s, the others 71 s and
  69 s. The machine was not otherwise idle. The median is reported, all runs are
  in the raw results.
- Timings at 12x use one timed pass per process (Amendment 1).
- Issue #66's envelope was not rerun. H1's 5 GiB minimum should fall, but by how
  much is not measured, and B0's minimum there is at most 1 GiB. Its verdict on
  RAM stands until it is measured again.
- One virtual machine with 4 CPUs. Engine commit `d60a753`, baseline `623545d`.
  Rust 1.98.0.
