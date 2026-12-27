fn main() {
    // usque-openvpn's build script links the OpenVPN3/mbedTLS static libraries
    // and, on Windows, only the MSVC system libraries. On the windows-gnu
    // target the C++ runtime is not implicit, so add libstdc++ explicitly.
    let target = std::env::var("TARGET").expect("Cargo target");
    if target.contains("windows") && target.contains("gnu") {
        // Append at the very end of the link line: rustc places `link-lib`
        // entries before the rlibs, and ld drops them as --as-needed.
        println!("cargo:rustc-link-arg=-lstdc++");
    }
}
