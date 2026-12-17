use slint_build::{CompilerConfiguration, DefaultTranslationContext};

fn main() {
    // Lets the tests find elements of the interface.
    let debug = std::env::var("PROFILE").is_ok_and(|p| p == "debug");
    let config = CompilerConfiguration::new()
        .with_debug_info(debug)
        .with_bundled_translations("lang")
        .with_default_translation_context(DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/main.slint", config).unwrap();
}
