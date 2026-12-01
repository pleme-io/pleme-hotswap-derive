{
  description = "Per-field compile-time-exhaustive hot-swap-safety classification for shikumi TieredConfig structs -- #[derive(HotSwap)] with #[hot_swap] / #[restart_required(reason=\"...\")] tagging. Every named field must carry exactly one tag; an untagged or double-tagged field is a compile_error!(). The derive emits `const FIELD_CLASSES: &[(&str, HotSwapClass)]` and `fn classify_change(&self, new: &Self) -> SwapDecision`, returning Free when every changed field is hot-swappable and RequiresRestart(reasons) otherwise -- so 'can this config change be applied to a running process?' is answered by the type system rather than by a runbook. Ships alongside pleme-hotswap, the dependency-free runtime crate holding HotSwapClass / SwapDecision / HotSwapClassifier.";

  inputs.substrate.url = "github:pleme-io/substrate";

  outputs =
    { substrate, ... }:
    substrate.rust.library {
      src = ./.;
      member = "pleme-hotswap-derive";
      tests.cargo = { };
    };
}
