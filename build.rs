//! Compresses the web page here, so that the device neither has to do it nor needs memory for it.

use std::io::Write;
use std::path::Path;

fn main() {
    let out = std::env::var("OUT_DIR").expect("cargo sets it");
    println!("cargo::rerun-if-changed=build.rs");
    for name in ["index.html", "icon.svg", "favicon.svg"] {
        println!("cargo::rerun-if-changed=web/{name}");
        let plain = std::fs::read(Path::new("web").join(name)).expect(name);
        let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        z.write_all(&plain).expect(name);
        std::fs::write(Path::new(&out).join(format!("{name}.gz")), z.finish().expect(name)).expect(name);
        let mut crc = flate2::Crc::new();
        crc.update(&plain);
        std::fs::write(Path::new(&out).join(format!("{name}.tag")), format!("\"{:08x}-{:x}\"", crc.sum(), plain.len())).expect(name);
    }
}
