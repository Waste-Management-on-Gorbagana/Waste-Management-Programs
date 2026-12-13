# Waste Management Master

The Master program is the foundation being developed for businesses and tools
in the Waste Management game on GORbagana. Its goal is to manage the rules
that connect a business to the tools it can use, including Sovereign.

## What it does

The current core handles protocol configuration: an authority can manage
settings such as pause state, stake requirements and session limits, and
transfer authority through a two-step process.

Additional business and tool functionality is being developed and tested
behind fixture features. This includes business records and ownership,
treasury and asset policies, tool registration and installation, and
integration paths for Sovereign. These are not available as production-ready
features in the default build.

## Status

**Development only: not approved for production or participant funds.** The
program has not been independently audited or verified on GORbagana.
Fixture features are for testing and must not be enabled for production.

## For developers

- `src/` contains the program, configuration and fixture implementations.
- `crates/tool-interface/` contains the shared interface for tools.
- [`../sovereign/`](../sovereign/README.md) contains the Sovereign protocol.

Run the default Master tests from the repository root with:

```text
cargo test --manifest-path master\Cargo.toml --locked
```

Building a deployable program requires additional tooling and configured
program identities. See the [repository README](../README.md) for the
overall project status.
