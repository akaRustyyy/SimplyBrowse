// Pre-compile the filter lists into a serialized adblock engine so startup skips parsing.
fn main() {
    // Load DLLs our exe imports (winsqlite3, WebView2Loader...) from System32 only, never from the exe's
    // folder: a page could drop a fake DLL into Downloads next to a portable copy (binary planting).
    println!("cargo:rustc-link-arg=/DEPENDENTLOADFLAG:0x800");
    embed_resource::compile("assets/icon.rc", embed_resource::NONE).manifest_optional().unwrap();
    let lists = ["easylist.txt", "easyprivacy.txt"];
    let mut text = String::new();
    for l in lists {
        println!("cargo:rerun-if-changed={l}");
        text += &std::fs::read_to_string(l).unwrap_or_else(|e| panic!("{l}: {e} (download from easylist.to)"));
        text.push('\n');
    }
    let engine = adblock::Engine::new_with_list_text(text);
    let out = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("engine.dat");
    std::fs::write(out, engine.serialize()).unwrap();
}
