# gitperoxide

A pure-Rust library built on [gitoxide](https://github.com/GitoxideLabs/gitoxide) (gix) that provides:

- push (a receive-pack client over HTTP(S))
- checkout into an existing worktree (switch / detach)
- pull (fast-forward only)

## Crates

| Crate | Purpose |
|---|---|
| `gitperoxide` | The library |
| `gitperoxide-testsuite` | Behaviour test suite using the git CLI as the reference (not published) |
| `gitperoxide-libgit2-compare` | Records differences from libgit2's checkout (not published) |

## Acknowledgements

gitperoxide depends on gitoxide for everything else: repository access, the object database, transports, fetch and more.
Thanks to the gitoxide maintainers and contributors.

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
