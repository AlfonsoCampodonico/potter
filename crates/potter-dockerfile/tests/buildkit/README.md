Test files of BuildKit's Dockerfile parser, unchanged: `frontend/dockerfile/parser/testfiles`,
`testfiles-negative` and `testfile-line` of https://github.com/moby/buildkit at v0.35.2, under the Apache
License 2.0 (`LICENSE`). `../corpus.rs` checks potter's parser against them, and `fuzz/` starts from them.

To update, copy the three directories from the new version, change the version here, and port the cases
that changed in `parser_heredoc_test.go`, `parser_test.go` and `json_test.go` to `../corpus.rs`.
