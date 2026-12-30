//! Compile the surface and triangle shaders at build time.
use std::{
    env,
    ffi::CStr,
    fs,
    path::{Path, PathBuf},
};
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::core::PCSTR;

fn bytes(blob: &ID3DBlob) -> &[u8] {
    // Both the allocation and its length belong to this COM object.
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
}

fn compile(out: &Path, source: &[u8], entry: &CStr, target: &CStr, flags: u32) {
    let mut code = None;
    let mut errors: Option<ID3DBlob> = None;
    let result = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            None,
            None,
            None,
            PCSTR(entry.as_ptr().cast()),
            PCSTR(target.as_ptr().cast()),
            flags,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = result {
        let detail = errors
            .as_ref()
            .map(|b| String::from_utf8_lossy(bytes(b)))
            .unwrap_or_default();
        panic!("shader {entry:?} {target:?}: {e}: {detail}");
    }
    let name = entry.to_str().unwrap();
    fs::write(
        out.join(format!("{name}.cso")),
        bytes(&code.expect("missing shader bytecode")),
    )
    .unwrap();
}

fn main() {
    println!("cargo:rerun-if-changed=src/menu.hlsl");
    println!("cargo:rerun-if-changed=src/world.hlsl");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    for entry in [c"vs", c"ps_menu", c"ps_shrink", c"ps_blur", c"ps_glass"] {
        let target = if entry == c"vs" { c"vs_5_0" } else { c"ps_5_0" };
        compile(
            &out,
            include_bytes!("src/menu.hlsl"),
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
        );
    }
    let world = include_bytes!("src/world.hlsl");
    compile(
        &out,
        world,
        c"world_vs",
        c"vs_5_0",
        D3DCOMPILE_OPTIMIZATION_LEVEL3,
    );
    compile(
        &out,
        world,
        c"world_ps",
        c"ps_5_0",
        D3DCOMPILE_OPTIMIZATION_LEVEL3,
    );
}
