use regex::Regex;
use std::{env, fmt::Write, fs, path::PathBuf};

fn main() {
    let openvr_driver_header_path =
        alvr_filesystem::workspace_dir().join("openvr/headers/openvr_driver.h");
    println!(
        "cargo:rerun-if-changed={}",
        openvr_driver_header_path.display()
    );

    let openvr_driver_header_string = fs::read_to_string(&openvr_driver_header_path)
        .expect("Missing openvr header files, did you clone the submodule?\n");

    let property_finder = Regex::new(
        r"(?m)^[\t ]+Prop_([A-Za-z\d_]+)_(Bool|Int32|Uint64|Float|Double|String|Vector3)[\t ]+= ([0-9]+)",
    )
    .unwrap();

    struct PropInfo {
        name: String,
        ty: String,
        code: String,
    }

    let mut prop_info = property_finder
        .captures_iter(&openvr_driver_header_string)
        .map(|cap| {
            let code = cap[3].into();
            let name = format!("{}{}", cap[1].replace('_', ""), &cap[2]);

            PropInfo {
                name,
                ty: cap[2].into(),
                code,
            }
        })
        .collect::<Vec<_>>();

    // OpenVR omits the `_Bool` suffix on Prop_Hmd_AllowsClientToControlTextureIndex.
    let allows_client_texture_index_finder =
        Regex::new(r"(?m)^[\t ]+Prop_Hmd_AllowsClientToControlTextureIndex[\t ]+= ([0-9]+)")
            .unwrap();
    if let Some(cap) = allows_client_texture_index_finder.captures(&openvr_driver_header_string) {
        let name = "HmdAllowsClientToControlTextureIndexBool".to_owned();
        if !prop_info.iter().any(|info| info.name == name) {
            prop_info.push(PropInfo {
                name,
                ty: "Bool".to_owned(),
                code: cap[1].into(),
            });
        }
    }

    let mut mappings_fn_string: String = String::from(
        r"
#[repr(u32)]
#[derive(SettingsSchema, Serialize, Deserialize, Clone, Copy, Debug)]
pub enum OpenvrPropKey {",
    );

    for info in &prop_info {
        write!(
            mappings_fn_string,
            r"
    {} = {},",
            info.name, info.code
        )
        .unwrap();
    }

    mappings_fn_string.push_str(
        r"
}

#[expect(clippy::match_same_arms)]
pub fn openvr_prop_key_to_type(key: OpenvrPropKey) -> OpenvrPropType {
    match key {",
    );

    for info in &prop_info {
        write!(
            mappings_fn_string,
            r"
        OpenvrPropKey::{} => OpenvrPropType::{},",
            info.name, info.ty
        )
        .unwrap();
    }

    mappings_fn_string.push_str(
        r"
    }
}
",
    );

    fs::write(
        PathBuf::from(env::var("OUT_DIR").unwrap()).join("openvr_property_keys.rs"),
        mappings_fn_string,
    )
    .unwrap();
}
