# What `kiln build` relies on

`kiln build` (kiln's `docs/building.md`) can hand a whole Dockerfile build to potter. It runs potter as a program,
so its flags, events and exit codes below are an interface: change none of them without a change to kiln.
`the_command_line_kiln_build_uses` in `crates/potter/tests/build.rs` checks them.

## The command

```sh
potter build --progress json --executor vm|ns --file FILE --tag NAME \
  [--stage STAGE] [--build-arg KEY[=VALUE]]... [--secret id=ID,src=FILE]... \
  [--no-cache] [--max-layers N] -- CONTEXT
```

- `FILE` and `CONTEXT` are absolute paths, and `FILE` may be outside `CONTEXT`.
- `--tag` needs no `--target`: a Dockerfile is one target.
- `KILN_HOME` is the store the image goes to. The rest of the environment is potter's own (`POTTER_HOME`,
  `VMKIT_SANDBOX`, proxies, registry credentials).
- There is no `--platform`: potter builds for the machine it runs on.

## The result

- Standard output is one JSON event per line ([plan-format.md](plan-format.md)), and nothing else. A reader ignores
  events and fields it doesn't know.
- A build that succeeds has exactly one `target_built` event. Its `reference` is `NAME`, and its `digest` is the
  image in the store. `NAME` points to that image before potter exits.
- A build that fails has no `target_built` event and leaves `NAME` as it was.
- What is refused before the first step runs (the Dockerfile, a flag, a base image that can't be resolved) is a
  message on standard error, with no event.
- The image has no kernel or kiln-init layer. `kiln build` adds the ones kiln pins.

| Exit code | Meaning |
|---|---|
| 0 | Built |
| 1 | A step of the build failed |
| 2 | Refused: the command line, the Dockerfile or the context |
| 3 | A sandbox violation |
| 4 | The machine, the network or a registry |
| 130 | Interrupted |
