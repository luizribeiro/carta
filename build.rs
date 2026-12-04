#[path = "carta_spec.rs"]
mod spec;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=carta_spec.rs");
    let generated = carta_codegen::generate(
        (spec::INITIAL_VIEW, spec::INITIAL_MODE),
        spec::VIEWS,
        spec::SCREENS,
        spec::PROMPTS,
        spec::BINDINGS,
    )?;
    let path = std::path::PathBuf::from(std::env::var_os("OUT_DIR").ok_or("missing OUT_DIR")?);
    std::fs::write(path.join("carta.rs"), generated)?;
    Ok(())
}
