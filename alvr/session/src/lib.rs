mod i18n_schema;
mod settings;

pub use i18n_schema::localize_schema;
pub use settings::*;
pub use settings_schema;

use alvr_common::{
    ALVR_VERSION, ConnectionState, ToAny,
    anyhow::{Result, bail},
    semver::Version,
};
use serde::{Deserialize, Serialize};
use serde_json as json;
use settings_schema::{NumberType, SchemaNode};
use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
};

// SessionSettings is similar to Settings but it contains every branch, even unused ones. This is
// the settings representation that the UI uses.
pub type SessionSettings = settings::SettingsDefault;

pub fn localized_settings_schema(default: SettingsDefault) -> SchemaNode {
    let mut schema = Settings::schema(default);
    i18n_schema::localize_schema(&mut schema, alvr_common::i18n::language());
    schema
}

// Stores client-negotiated streaming parameters that are needed by C++ before
// InitializeStreaming() is called (HMD device registration). Settings-derived fields are read
// directly from the settings section of session.json and do not need to be duplicated here.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct SteamvrHmdInitConfig {
    pub eye_resolution_width: u32,
    pub eye_resolution_height: u32,
    pub target_eye_resolution_width: u32,
    pub target_eye_resolution_height: u32,
    pub refresh_rate: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ClientConnectionConfig {
    pub display_name: String,
    pub current_ip: Option<IpAddr>,
    pub manual_ips: HashSet<IpAddr>,
    pub trusted: bool,
    pub connection_state: ConnectionState,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SessionConfig {
    pub server_version: Version,
    // The hashmap key is the hostname
    pub client_connections: HashMap<String, ClientConnectionConfig>,
    pub session_settings: SessionSettings,
    pub restart_settings_hash: u64,
    pub steamvr_hmd_init_config: SteamvrHmdInitConfig,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            server_version: ALVR_VERSION.clone(),
            client_connections: HashMap::new(),
            session_settings: settings::session_settings_default(),
            restart_settings_hash: 0,
            steamvr_hmd_init_config: SteamvrHmdInitConfig {
                // avoid realistic resolutions, as on first start, on Linux, it
                // could trigger direct mode on an existing monitor
                eye_resolution_width: 800,
                eye_resolution_height: 900,
                target_eye_resolution_width: 800,
                target_eye_resolution_height: 900,
                refresh_rate: 60,
            },
        }
    }
}

impl SessionConfig {
    // If json_value is not a valid representation of SessionConfig (because of version upgrade),
    // use some fuzzy logic to extrapolate as much information as possible.
    // Since SessionConfig cannot have a schema (because SessionSettings would need to also have a
    // schema, but it is generated out of our control), we only do basic name checking on fields and
    // deserialization will fail if the type of values does not match. Because of this,
    // `session_settings` must be handled separately to do a better job of retrieving data using the
    // settings schema.
    pub fn merge_from_json(&mut self, json_value: &json::Value) -> Result<()> {
        const SESSION_SETTINGS_STR: &str = "session_settings";

        if let Ok(session_desc) = Self::deserialize(json_value) {
            *self = session_desc;
            return Ok(());
        }

        let mut json_value = json_value.clone();
        // SettingsSchema doesn't forward serde defaults to HandSkeletonConfigDefault.
        // Retry before extrapolation so manual button mappings survive the upgrade.
        if let Some(json::Value::Object(skeleton)) = json_value
            .pointer_mut("/session_settings/headset/controllers/content/hand_skeleton/content")
            && !skeleton.contains_key("force_estimated")
        {
            skeleton.insert("force_estimated".into(), json::Value::Bool(false));
            if let Ok(session_desc) = Self::deserialize(&json_value) {
                *self = session_desc;
                return Ok(());
            }
        }
        if let Some(sink) =
            json_value.pointer_mut("/session_settings/headset/face_tracking/content/sink")
            && sink.get("social_presence").is_none()
            && matches!(
                sink.get("variant").and_then(json::Value::as_str),
                Some("VrchatEyeOsc" | "VrcFaceTracking")
            )
        {
            let social_presence = sink.take();
            *sink = json::json!({
                "social_presence": { "enabled": true, "content": social_presence },
                "eye_tracked_foveated_encoding": false,
            });
        }

        // Legacy fixed-foveation parameters moved into the ALVR FFR algorithm variant.
        if let Some(foveated_encoding) =
            json_value.pointer_mut("/session_settings/video/foveated_encoding/content")
            && foveated_encoding.get("algorithm").is_none()
            && let Some(content) = foveated_encoding.as_object_mut()
        {
            let mut algorithm = json::json!({ "variant": "AlvrFfr", "AlvrFfr": {} });
            for field in ["center_size", "center_shift", "edge_ratio"] {
                if let Some(value) = content.remove(field) {
                    algorithm["AlvrFfr"][field] = value;
                }
            }
            content.insert("algorithm".into(), algorithm);
        }

        // Note: unwrap is safe because current session is expected to serialize correctly
        let old_session_json = json::to_value(self.clone()).unwrap();
        let old_session_fields = old_session_json.as_object().unwrap();

        let maybe_session_settings_json =
            json_value
                .get(SESSION_SETTINGS_STR)
                .map(|new_session_settings_json| {
                    extrapolate_session_settings_from_session_settings(
                        &old_session_fields[SESSION_SETTINGS_STR],
                        new_session_settings_json,
                        &Settings::schema(settings::session_settings_default()),
                    )
                });

        let new_fields = old_session_fields
            .iter()
            .map(|(name, json_field_value)| {
                let new_json_field_value = if name == SESSION_SETTINGS_STR {
                    json::to_value(settings::session_settings_default()).unwrap()
                } else {
                    json_value.get(name).unwrap_or(json_field_value).clone()
                };
                (name.clone(), new_json_field_value)
            })
            .collect();
        // Failure to extrapolate other session_desc fields is not notified.
        let mut session_desc_mut =
            json::from_value::<SessionConfig>(json::Value::Object(new_fields)).unwrap_or_default();

        match maybe_session_settings_json
            .to_any()
            .and_then(|s| serde_json::from_value::<SessionSettings>(s).map_err(|e| e.into()))
        {
            Ok(session_settings) => {
                session_desc_mut.session_settings = session_settings;
                *self = session_desc_mut;
                Ok(())
            }
            Err(e) => {
                *self = session_desc_mut;

                bail!("Error while deserializing extrapolated session settings: {e}")
            }
        }
    }

    pub fn to_settings(&self) -> Settings {
        let session_settings_json = json::to_value(&self.session_settings).unwrap();
        let schema = Settings::schema(settings::session_settings_default());

        json::from_value::<Settings>(json_session_settings_to_settings(
            &session_settings_json,
            &schema,
        ))
        .map_err(|e| dbg!(e))
        .unwrap()
    }
}

// Current data extrapolation strategy: match both field name and value type exactly.
// Integer bounds are not validated, if they do not match the schema, deserialization will fail and
// all data is lost.
// Future strategies: check if value respects schema constraints, fuzzy field name matching, accept
// integer to float and float to integer, tree traversal.
fn extrapolate_session_settings_from_session_settings(
    old_session_settings: &json::Value,
    new_session_settings: &json::Value,
    schema: &SchemaNode,
) -> json::Value {
    match schema {
        SchemaNode::Section {
            entries,
            gui_collapsible,
        } => json::Value::Object({
            let mut entries: json::Map<String, json::Value> = entries
                .iter()
                .map(|named_entry| {
                    let value_json = extrapolate_session_settings_from_session_settings(
                        &old_session_settings[&named_entry.name],
                        &new_session_settings[&named_entry.name],
                        &named_entry.content,
                    );
                    (named_entry.name.clone(), value_json)
                })
                .collect();

            if *gui_collapsible {
                let collapsed_json = if new_session_settings["gui_collapsed"].is_boolean() {
                    new_session_settings["gui_collapsed"].clone()
                } else {
                    old_session_settings["gui_collapsed"].clone()
                };
                entries.insert("gui_collapsed".into(), collapsed_json);
            }

            entries
        }),

        SchemaNode::Choice { variants, .. } => {
            let variant_json = json::from_value(new_session_settings["variant"].clone())
                .ok()
                .filter(|variant_str| {
                    variants
                        .iter()
                        .any(|named_entry| *variant_str == named_entry.name)
                })
                .map_or_else(
                    || old_session_settings["variant"].clone(),
                    json::Value::String,
                );

            let mut fields: json::Map<_, _> = variants
                .iter()
                .filter_map(|named_entry| {
                    named_entry.content.as_ref().map(|data_schema| {
                        let value_json = extrapolate_session_settings_from_session_settings(
                            &old_session_settings[&named_entry.name],
                            &new_session_settings[&named_entry.name],
                            data_schema,
                        );
                        (named_entry.name.clone(), value_json)
                    })
                })
                .collect();
            fields.insert("variant".into(), variant_json);

            json::Value::Object(fields)
        }

        SchemaNode::Optional { content, .. } => {
            let set_value = new_session_settings["set"]
                .as_bool()
                .unwrap_or_else(|| old_session_settings["set"].as_bool().unwrap());

            let content_json = extrapolate_session_settings_from_session_settings(
                &old_session_settings["content"],
                &new_session_settings["content"],
                content,
            );

            json::json!({
                "set": set_value,
                "content": content_json
            })
        }

        SchemaNode::Switch { content, .. } => {
            let enabled = new_session_settings["enabled"]
                .as_bool()
                .unwrap_or_else(|| old_session_settings["enabled"].as_bool().unwrap());

            let content_json = extrapolate_session_settings_from_session_settings(
                &old_session_settings["content"],
                &new_session_settings["content"],
                content,
            );

            json::json!({
                "enabled": enabled,
                "content": content_json
            })
        }

        SchemaNode::Boolean { .. } => {
            if new_session_settings.is_boolean() {
                new_session_settings.clone()
            } else {
                old_session_settings.clone()
            }
        }

        SchemaNode::Number { ty, .. } => {
            if let Some(value) = new_session_settings.as_f64() {
                match ty {
                    NumberType::UnsignedInteger => json::Value::from(value.abs() as u64),
                    NumberType::SignedInteger => json::Value::from(value as i64),
                    NumberType::Float => new_session_settings.clone(),
                }
            } else {
                old_session_settings.clone()
            }
        }

        SchemaNode::Text { .. } => {
            if new_session_settings.is_string() {
                new_session_settings.clone()
            } else {
                old_session_settings.clone()
            }
        }

        SchemaNode::Array(array_schema) => {
            let gui_collapsed = new_session_settings["gui_collapsed"]
                .as_bool()
                .unwrap_or_else(|| old_session_settings["gui_collapsed"].as_bool().unwrap());

            let array_vec = array_schema
                .iter()
                .enumerate()
                .map(|(idx, schema)| {
                    extrapolate_session_settings_from_session_settings(
                        &old_session_settings["content"][idx],
                        &new_session_settings["content"][idx],
                        schema,
                    )
                })
                .collect::<Vec<_>>();

            json::json!({
                "gui_collapsed": gui_collapsed,
                "content": array_vec
            })
        }

        SchemaNode::Vector {
            default_element, ..
        } => {
            let gui_collapsed = new_session_settings["gui_collapsed"]
                .as_bool()
                .unwrap_or_else(|| old_session_settings["gui_collapsed"].as_bool().unwrap());

            let element_json = extrapolate_session_settings_from_session_settings(
                &old_session_settings["element"],
                &new_session_settings["element"],
                default_element,
            );

            let content_json =
                json::from_value::<Vec<json::Value>>(new_session_settings["content"].clone())
                    .ok()
                    .map(|vec| {
                        vec.iter()
                            .enumerate()
                            .map(|(idx, new_element)| {
                                extrapolate_session_settings_from_session_settings(
                                    &old_session_settings["content"]
                                        .get(idx)
                                        .cloned()
                                        .unwrap_or_else(|| element_json.clone()),
                                    new_element,
                                    default_element,
                                )
                            })
                            .collect()
                    })
                    .map_or_else(
                        || old_session_settings["content"].clone(),
                        json::Value::Array,
                    );

            json::json!({
                "gui_collapsed": gui_collapsed,
                "element": element_json,
                "content": content_json
            })
        }

        SchemaNode::Dictionary { default_value, .. } => {
            let gui_collapsed = new_session_settings["gui_collapsed"]
                .as_bool()
                .unwrap_or_else(|| old_session_settings["gui_collapsed"].as_bool().unwrap());

            let key_str = new_session_settings["key"]
                .as_str()
                .unwrap_or_else(|| old_session_settings["key"].as_str().unwrap());

            let value_json = extrapolate_session_settings_from_session_settings(
                &old_session_settings["value"],
                &new_session_settings["value"],
                default_value,
            );

            let content_json = json::from_value::<HashMap<String, json::Value>>(
                new_session_settings["content"].clone(),
            )
            .ok()
            .map(|map| {
                map.iter()
                    .map(|(key, new_value)| {
                        let value = extrapolate_session_settings_from_session_settings(
                            &old_session_settings["content"]
                                .get(key)
                                .cloned()
                                .unwrap_or_else(|| value_json.clone()),
                            new_value,
                            default_value,
                        );
                        (key, value)
                    })
                    .map(|(key, value)| {
                        json::Value::Array(vec![json::Value::String(key.clone()), value])
                    })
                    .collect()
            })
            .map_or_else(
                || old_session_settings["content"].clone(),
                json::Value::Array,
            );

            json::json!({
                "gui_collapsed": gui_collapsed,
                "key": key_str,
                "value": value_json,
                "content": content_json
            })
        }
        _ => unreachable!(),
    }
}

// session_settings does not get validated here, it must be already valid
fn json_session_settings_to_settings(
    session_settings: &json::Value,
    schema: &SchemaNode,
) -> json::Value {
    match schema {
        SchemaNode::Section { entries, .. } => json::Value::Object(
            entries
                .iter()
                .map(|named_entry| {
                    (
                        named_entry.name.clone(),
                        json_session_settings_to_settings(
                            &session_settings[&named_entry.name],
                            &named_entry.content,
                        ),
                    )
                })
                .collect(),
        ),

        SchemaNode::Choice { variants, .. } => {
            let variant = session_settings["variant"].as_str().unwrap();
            let maybe_content = variants
                .iter()
                .find(|named_entry| named_entry.name == variant)
                .and_then(|named_entry| named_entry.content.as_ref())
                .map(|data_schema| {
                    json_session_settings_to_settings(&session_settings[variant], data_schema)
                });
            if let Some(content) = maybe_content {
                json::json!({ variant: content })
            } else {
                json::Value::String(variant.to_owned())
            }
        }

        SchemaNode::Optional { content, .. } => {
            if session_settings["set"].as_bool().unwrap() {
                json_session_settings_to_settings(&session_settings["content"], content)
            } else {
                json::Value::Null
            }
        }

        SchemaNode::Switch { content, .. } => {
            if session_settings["enabled"].as_bool().unwrap() {
                let content =
                    json_session_settings_to_settings(&session_settings["content"], content);

                json::json!({ "Enabled": content })
            } else {
                json::Value::String("Disabled".into())
            }
        }

        SchemaNode::Boolean { .. } | SchemaNode::Number { .. } | SchemaNode::Text { .. } => {
            session_settings.clone()
        }

        SchemaNode::Array(array_schema) => json::Value::Array(
            array_schema
                .iter()
                .enumerate()
                .map(|(idx, element_schema)| {
                    json_session_settings_to_settings(
                        &session_settings["content"][idx],
                        element_schema,
                    )
                })
                .collect(),
        ),

        SchemaNode::Vector {
            default_element, ..
        } => json::to_value(
            session_settings["content"]
                .as_array()
                .unwrap()
                .iter()
                .map(|element_json| {
                    json_session_settings_to_settings(element_json, default_element)
                })
                .collect::<Vec<_>>(),
        )
        .unwrap(),

        SchemaNode::Dictionary { default_value, .. } => json::to_value(
            json::from_value::<Vec<(String, json::Value)>>(session_settings["content"].clone())
                .unwrap()
                .into_iter()
                .map(|(key, value_json)| {
                    (
                        key,
                        json_session_settings_to_settings(&value_json, default_value),
                    )
                })
                .collect::<Vec<_>>(),
        )
        .unwrap(),
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_manual_session_to_settings() {
        let default = session_settings_default();
        let settings_schema = json::to_value(&default).unwrap();
        let schema = Settings::schema(default);

        let _settings = json::from_value::<Settings>(json_session_settings_to_settings(
            &settings_schema,
            &schema,
        ))
        .err();
    }

    #[test]
    fn test_session_to_settings() {
        let _settings = SessionConfig::default().to_settings();
    }

    #[test]
    fn legacy_hand_skeleton_preserves_manual_bindings_and_gestures() {
        let mut session = SessionConfig::default();
        let controllers = &mut session.session_settings.headset.controllers.content;
        controllers.hand_skeleton.content.steamvr_input_2_0 = false;
        controllers.hand_tracking_interaction.enabled = true;
        controllers.hand_tracking_interaction.content.activation_delay = 175;
        controllers.button_mappings.set = true;
        let mappings = &mut controllers.button_mappings.content;
        let mut targets = mappings.value.clone();
        let source = "/user/hand/left/input/y/click";
        let destination = "/user/hand/left/input/x/click";
        let mut target = targets.element.clone();
        target.destination = destination.into();
        targets.content.push(target);
        mappings.content.push((source.into(), targets));

        let mut legacy = json::to_value(session).unwrap();
        legacy["session_settings"]["headset"]["controllers"]["content"]["hand_skeleton"]["content"]
            .as_object_mut()
            .unwrap()
            .remove("force_estimated");

        let mut restored = SessionConfig::default();
        restored.merge_from_json(&legacy).unwrap();
        let settings = restored.to_settings();
        let controllers = settings.headset.controllers.as_option().unwrap();
        let skeleton = controllers.hand_skeleton.as_option().unwrap();
        assert!(!skeleton.steamvr_input_2_0 && !skeleton.force_estimated);
        let gestures = controllers.hand_tracking_interaction.as_option().unwrap();
        assert_eq!(gestures.activation_delay, 175);
        let mappings = controllers.button_mappings.as_ref().unwrap();
        assert_eq!(mappings[0].0, source);
        assert_eq!(mappings[0].1[0].destination, destination);
    }

    #[test]
    fn test_vrc_native_osc_setting_preserves_existing_sessions() {
        let mut legacy = json::to_value(SessionConfig::default()).unwrap();
        let face_tracking = &mut legacy["session_settings"]["headset"]["face_tracking"];
        face_tracking["enabled"] = json::json!(true);
        let osc = &mut face_tracking["content"]["eye_tracking_osc_override"];
        osc["enabled"] = json::json!(true);
        osc["content"]
            .as_object_mut()
            .unwrap()
            .remove("accept_vrc_native");

        let mut session = SessionConfig::default();
        session.merge_from_json(&legacy).unwrap();
        let settings = session.to_settings();
        let osc = settings
            .headset
            .face_tracking
            .as_option()
            .unwrap()
            .eye_tracking_osc_override
            .as_option()
            .unwrap();
        assert_eq!(osc.port, 9945);
        assert!(osc.accept_vrc_native);
    }

    #[test]
    fn test_session_extrapolation_trivial() {
        SessionConfig::default()
            .merge_from_json(&json::to_value(SessionConfig::default()).unwrap())
            .unwrap();
    }

    #[test]
    fn test_session_extrapolation_diff() {
        let input_json_string = r#"{
            "session_settings": {
              "fjdshfks": false,
              "video": {
                "preferred_fps": 60.0
              },
              "headset": {
                "gui_collapsed": false,
                "controllers": {
                  "enabled": false
                }
              }
            }
          }"#;

        let mut session = SessionConfig::default();
        session
            .merge_from_json(&json::from_str(input_json_string).unwrap())
            .unwrap();

        let settings = session.to_settings();

        assert_eq!(settings.video.preferred_fps, 60.0);
        assert!(settings.headset.controllers.as_option().is_none());
    }

    #[test]
    fn test_session_migration_missing_enable_usb_ncm() {
        let mut legacy_json = json::to_value(SessionConfig::default()).unwrap();
        legacy_json["session_settings"]["video"]["preferred_fps"] = json::json!(90.0);
        legacy_json["session_settings"]["connection"]["web_server_port"] = json::json!(8089);
        legacy_json["session_settings"]["connection"]["client_discovery"]["enabled"] =
            json::json!(false);

        let removed = legacy_json["session_settings"]["connection"]
            .as_object_mut()
            .unwrap()
            .remove("enable_usb_ncm");
        assert!(removed.is_some());

        let mut session = SessionConfig::default();
        session.merge_from_json(&legacy_json).unwrap();

        assert!(session.session_settings.connection.enable_usb_ncm);
        let settings = session.to_settings();
        assert!(settings.connection.enable_usb_ncm);
        assert_eq!(settings.video.preferred_fps, 90.0);
        assert_eq!(settings.connection.web_server_port, 8089);
        assert!(settings.connection.client_discovery.as_option().is_none());

        // Explicit false value must also be preserved when present.
        legacy_json["session_settings"]["connection"]["enable_usb_ncm"] = json::json!(false);
        let mut disabled_session = SessionConfig::default();
        disabled_session.merge_from_json(&legacy_json).unwrap();
        assert!(!disabled_session.session_settings.connection.enable_usb_ncm);
        assert!(!disabled_session.to_settings().connection.enable_usb_ncm);
    }

    fn unwrap_transparent(mut node: &SchemaNode) -> &SchemaNode {
        loop {
            match node {
                SchemaNode::Optional { content, .. } | SchemaNode::Switch { content, .. } => {
                    node = content;
                }
                SchemaNode::Vector {
                    default_element, ..
                } => {
                    node = default_element;
                }
                SchemaNode::Dictionary { default_value, .. } => {
                    node = default_value;
                }
                _ => return node,
            }
        }
    }

    fn find_entry<'a>(
        schema: &'a SchemaNode,
        path: &str,
    ) -> (&'a HashMap<String, String>, Option<&'a SchemaNode>) {
        let mut current = Some(schema);
        let mut last_strings = None;

        for segment in path.split('.') {
            let node = unwrap_transparent(
                current.unwrap_or_else(|| panic!("no content node before segment `{segment}` in `{path}`")),
            );
            match node {
                SchemaNode::Section { entries, .. } => {
                    let entry = entries
                        .iter()
                        .find(|e| e.name == segment)
                        .unwrap_or_else(|| panic!("missing section entry `{segment}` in `{path}`"));
                    last_strings = Some(&entry.strings);
                    current = Some(&entry.content);
                }
                SchemaNode::Choice { variants, .. } => {
                    let variant = variants
                        .iter()
                        .find(|v| v.name == segment)
                        .unwrap_or_else(|| panic!("missing choice variant `{segment}` in `{path}`"));
                    last_strings = Some(&variant.strings);
                    current = variant.content.as_ref();
                }
                other => panic!("unexpected node {other:?} before segment `{segment}` in `{path}`"),
            }
        }

        (last_strings.expect("path must not be empty"), current)
    }

    fn contains_cjk(text: &str) -> bool {
        text.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c))
    }

    fn assert_no_cjk_in_schema(node: &SchemaNode, path: &str) {
        match node {
            SchemaNode::Section { entries, .. } => {
                for entry in entries {
                    let child_path = if path.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{path}.{}", entry.name)
                    };
                    for (k, v) in &entry.strings {
                        assert!(
                            !contains_cjk(v),
                            "unexpected CJK in English schema at `{child_path}.{k}`: {v:?}"
                        );
                    }
                    assert_no_cjk_in_schema(&entry.content, &child_path);
                }
            }
            SchemaNode::Choice { variants, .. } => {
                for variant in variants {
                    let child_path = if path.is_empty() {
                        variant.name.clone()
                    } else {
                        format!("{path}.{}", variant.name)
                    };
                    for (k, v) in &variant.strings {
                        assert!(
                            !contains_cjk(v),
                            "unexpected CJK in English schema at `{child_path}.{k}`: {v:?}"
                        );
                    }
                    if let Some(content) = &variant.content {
                        assert_no_cjk_in_schema(content, &child_path);
                    }
                }
            }
            SchemaNode::Optional { content, .. } | SchemaNode::Switch { content, .. } => {
                assert_no_cjk_in_schema(content, path);
            }
            SchemaNode::Array(elements) => {
                for element in elements {
                    assert_no_cjk_in_schema(element, path);
                }
            }
            SchemaNode::Vector {
                default_element, ..
            } => assert_no_cjk_in_schema(default_element, path),
            SchemaNode::Dictionary { default_value, .. } => {
                assert_no_cjk_in_schema(default_value, path);
            }
            SchemaNode::Number { suffix, .. } => {
                if let Some(suffix) = suffix {
                    assert!(
                        !contains_cjk(suffix),
                        "unexpected CJK in English schema suffix at `{path}`: {suffix:?}"
                    );
                }
            }
            _ => {}
        }
    }

    #[test]
    fn test_settings_schema_en_verbatim() {
        let mut schema = Settings::schema(session_settings_default());
        localize_schema(&mut schema, alvr_common::Language::En);

        assert_no_cjk_in_schema(&schema, "");

        for tab in ["video", "audio", "headset", "connection", "extra"] {
            let (strings, _) = find_entry(&schema, tab);
            assert!(
                !strings.contains_key("display_name"),
                "upstream English top-level tab `{tab}` should not have custom display_name"
            );
        }

        let (ncm_strings, _) = find_entry(&schema, "connection.enable_usb_ncm");
        assert_eq!(
            ncm_strings.get("display_name").map(String::as_str),
            Some("Enable USB NCM")
        );
        assert!(
            ncm_strings
                .get("help")
                .is_some_and(|h| h.contains("USB NCM direct networking"))
        );

        for (path, expected_name) in [
            ("video.foveated_encoding.algorithm", "Encoding algorithm"),
            ("video.foveated_encoding.algorithm.AlvrFfr", "ALVR FFR"),
            (
                "video.foveated_encoding.algorithm.Nonlinear",
                "WiVRn continuous nonlinear (experimental)",
            ),
            (
                "video.foveated_encoding.algorithm.Nonlinear.encoded_scale",
                "Encoded scale",
            ),
        ] {
            let (strings, _) = find_entry(&schema, path);
            assert_eq!(
                strings.get("display_name").map(String::as_str),
                Some(expected_name),
                "unexpected En display_name at `{path}`"
            );
            assert!(
                strings.get("help").is_some_and(|h| !h.trim().is_empty()),
                "missing En help at `{path}`"
            );
        }

        let (_, Some(SchemaNode::Number { suffix, .. })) =
            find_entry(&schema, "video.max_buffering_frames")
        else {
            panic!("expected Number node for video.max_buffering_frames");
        };
        assert_eq!(suffix.as_deref(), Some(" frames"));

        #[cfg(feature = "slice-stream-gpl")]
        {
            for (path, expected_name) in [
                ("video.slice_stream", "Parallel slice streaming (GPL)"),
                ("video.slice_stream.layout_mode", "Slice layout mode"),
                ("video.slice_stream.layout_mode.EyeSplit2", "2-Eye Split"),
                (
                    "video.slice_stream.layout_mode.FullFrameHorizontalStrips",
                    "Full-Frame Horizontal Strips",
                ),
                (
                    "video.slice_stream.layout_mode.PerEyeHorizontalStrips",
                    "Per-Eye Horizontal Strips",
                ),
                (
                    "video.slice_stream.layout_mode.PerEyeTileGrid",
                    "Per-Eye Tile Grid",
                ),
                ("video.slice_stream.slice_count", "Slice count"),
                ("video.slice_stream.overlap_px", "Interior overlap band"),
                ("video.slice_stream.feather_px", "Overlap feather width"),
                ("video.slice_stream.assembly_policy", "Frame assembly policy"),
                (
                    "video.slice_stream.assembly_policy.StrictAtomic",
                    "Strict Atomic",
                ),
                (
                    "video.slice_stream.assembly_policy.PartialCarryover",
                    "Partial Carryover",
                ),
                (
                    "video.slice_stream.adaptive_bitrate_alpha",
                    "Adaptive bitrate complexity blend",
                ),
                (
                    "video.slice_stream.urgent_bitrate_cooldown_ms",
                    "Congestion backoff cooldown",
                ),
            ] {
                let (strings, _) = find_entry(&schema, path);
                assert_eq!(
                    strings.get("display_name").map(String::as_str),
                    Some(expected_name),
                    "unexpected En display_name at `{path}`"
                );
                assert!(
                    strings.get("help").is_some_and(|h| !h.trim().is_empty()),
                    "missing En help at `{path}`"
                );
            }
            let (slice_root_strings, _) = find_entry(&schema, "video.slice_stream");
            assert!(
                slice_root_strings
                    .get("notice")
                    .is_some_and(|n| !n.trim().is_empty()),
                "missing En notice at `video.slice_stream`"
            );
        }
    }

    #[test]
    fn test_settings_schema_zh_cn_and_zero_unused_keys() {
        let entry_keys = i18n_schema::all_zh_cn_entry_keys();
        assert!(
            entry_keys.windows(2).all(|w| w[0] < w[1]),
            "ZH_CN_ENTRIES must be strictly sorted for binary search"
        );
        let suffix_keys = i18n_schema::all_zh_cn_suffix_keys();
        assert!(
            suffix_keys.windows(2).all(|w| w[0] < w[1]),
            "ZH_CN_SUFFIXES must be strictly sorted for binary search"
        );

        let mut schema = Settings::schema(session_settings_default());
        let matched = i18n_schema::localize_zh_cn_and_collect_matches(&mut schema);

        let unused_entries: Vec<&str> = entry_keys
            .into_iter()
            .filter(|k| !matched.entries.contains(*k))
            .collect();
        assert!(
            unused_entries.is_empty(),
            "unused ZH_CN_ENTRIES keys: {unused_entries:?}"
        );

        let unused_suffixes: Vec<&str> = suffix_keys
            .into_iter()
            .filter(|k| !matched.suffixes.contains(*k))
            .collect();
        assert!(
            unused_suffixes.is_empty(),
            "unused ZH_CN_SUFFIXES keys: {unused_suffixes:?}"
        );

        for (path, expected_name) in [
            ("video", "视频"),
            ("audio", "音频"),
            ("headset", "头显"),
            ("connection", "连接"),
            ("extra", "其他"),
            ("connection.enable_usb_ncm", "启用 USB NCM"),
            ("connection.wired_client_type.Store", "应用商店版"),
            ("connection.wired_client_type.Github", "GitHub 版"),
            ("connection.wired_client_type.Custom", "自定义"),
            ("extra.logging.notification_level.Error", "错误"),
            ("extra.logging.notification_level.Warning", "警告"),
            ("extra.logging.notification_level.Info", "信息"),
            ("extra.logging.notification_level.Debug", "调试"),
            ("extra.logging.client_log_report_level.Error", "错误"),
            ("extra.logging.client_log_report_level.Warning", "警告"),
            ("extra.logging.client_log_report_level.Info", "信息"),
            ("extra.logging.client_log_report_level.Debug", "调试"),
            ("extra.logging.debug_groups.server_impl", "服务端实现"),
            ("extra.logging.debug_groups.decoder", "解码器"),
            ("video.color_correction.sharpening", "锐化"),
            ("video.clientside_post_processing.sharpening", "锐化"),
            ("video.foveated_encoding.algorithm", "注视点编码算法"),
            ("video.foveated_encoding.algorithm.AlvrFfr", "ALVR FFR"),
            (
                "video.foveated_encoding.algorithm.AlvrFfr.center_size",
                "中心区域大小",
            ),
            (
                "video.foveated_encoding.algorithm.Nonlinear",
                "WiVRn 连续非线性（实验性）",
            ),
            (
                "video.foveated_encoding.algorithm.Nonlinear.encoded_scale",
                "编码缩放",
            ),
            ("headset.controllers.hand_tracking_interaction", "手势交互"),
            (
                "headset.controllers.hand_tracking_interaction.only_touch",
                "仅触发触摸",
            ),
            ("extra.capture", "捕获与录制"),
            ("extra.capture.rolling_video_files", "循环分段录像"),
            ("extra.language", "界面语言"),
            ("extra.language.System", "跟随系统"),
            ("extra.language.SimplifiedChinese", "简体中文"),
            #[cfg(feature = "slice-stream-gpl")]
            ("video.slice_stream", "并行切片串流 (GPL)"),
            #[cfg(feature = "slice-stream-gpl")]
            ("video.slice_stream.layout_mode", "切片布局模式"),
            #[cfg(feature = "slice-stream-gpl")]
            ("video.slice_stream.layout_mode.EyeSplit2", "左右眼双分屏"),
            #[cfg(feature = "slice-stream-gpl")]
            (
                "video.slice_stream.layout_mode.FullFrameHorizontalStrips",
                "全帧水平条带",
            ),
            #[cfg(feature = "slice-stream-gpl")]
            (
                "video.slice_stream.layout_mode.PerEyeHorizontalStrips",
                "单眼水平条带",
            ),
            #[cfg(feature = "slice-stream-gpl")]
            ("video.slice_stream.layout_mode.PerEyeTileGrid", "单眼二维网格"),
            #[cfg(feature = "slice-stream-gpl")]
            ("video.slice_stream.slice_count", "切片数量"),
            #[cfg(feature = "slice-stream-gpl")]
            ("video.slice_stream.overlap_px", "内部重叠带宽"),
            #[cfg(feature = "slice-stream-gpl")]
            ("video.slice_stream.feather_px", "重叠羽化宽度"),
            #[cfg(feature = "slice-stream-gpl")]
            ("video.slice_stream.assembly_policy", "帧重组策略"),
            #[cfg(feature = "slice-stream-gpl")]
            ("video.slice_stream.assembly_policy.StrictAtomic", "严格原子"),
            #[cfg(feature = "slice-stream-gpl")]
            ("video.slice_stream.assembly_policy.PartialCarryover", "部分沿用"),
            #[cfg(feature = "slice-stream-gpl")]
            ("video.slice_stream.adaptive_bitrate_alpha", "自适应码率复杂度权重"),
            #[cfg(feature = "slice-stream-gpl")]
            ("video.slice_stream.urgent_bitrate_cooldown_ms", "拥塞降码率冷却时间"),
        ] {
            let (strings, _) = find_entry(&schema, path);
            assert_eq!(
                strings.get("display_name").map(String::as_str),
                Some(expected_name),
                "unexpected ZhCn display_name at `{path}`"
            );
        }

        let (ncm_strings, _) = find_entry(&schema, "connection.enable_usb_ncm");
        assert!(
            ncm_strings
                .get("help")
                .is_some_and(|h| h.contains("USB NCM 网络直连"))
        );

        for path in [
            "video.foveated_encoding.algorithm.AlvrFfr",
            "video.foveated_encoding.algorithm.Nonlinear",
            "video.foveated_encoding.algorithm.Nonlinear.encoded_scale",
        ] {
            let (strings, _) = find_entry(&schema, path);
            assert!(
                strings.get("help").is_some_and(|h| !h.trim().is_empty()),
                "missing ZhCn help at `{path}`"
            );
        }

        for path in [
            "video.max_buffering_frames",
            "video.bitrate.mode.Adaptive.decoder_latency_limiter.latency_overstep_frames",
            "headset.controllers.steamvr_pipeline_frames",
            "connection.statistics_history_size",
        ] {
            let (_, Some(SchemaNode::Number { suffix, .. })) = find_entry(&schema, path) else {
                panic!("expected Number node at `{path}`");
            };
            assert_eq!(
                suffix.as_deref(),
                Some(" 帧"),
                "unexpected ZhCn suffix at `{path}`"
            );
        }

        let (mic_strings, _) = find_entry(&schema, "audio.microphone");
        #[cfg(windows)]
        assert!(mic_strings.contains_key("notice"));
        #[cfg(not(windows))]
        assert!(!mic_strings.contains_key("notice"));

        let (script_strings, _) = find_entry(&schema, "connection.enable_on_connect_script");
        #[cfg(windows)]
        assert!(
            script_strings
                .get("help")
                .is_some_and(|h| h.contains("on_connect.bat"))
        );
        #[cfg(not(windows))]
        assert!(
            script_strings
                .get("help")
                .is_some_and(|h| h.contains("on_connect.sh"))
        );

        #[cfg(feature = "slice-stream-gpl")]
        {
            for path in [
                "video.slice_stream",
                "video.slice_stream.layout_mode",
                "video.slice_stream.layout_mode.EyeSplit2",
                "video.slice_stream.layout_mode.FullFrameHorizontalStrips",
                "video.slice_stream.layout_mode.PerEyeHorizontalStrips",
                "video.slice_stream.layout_mode.PerEyeTileGrid",
                "video.slice_stream.slice_count",
                "video.slice_stream.overlap_px",
                "video.slice_stream.feather_px",
                "video.slice_stream.assembly_policy",
                "video.slice_stream.assembly_policy.StrictAtomic",
                "video.slice_stream.assembly_policy.PartialCarryover",
                "video.slice_stream.adaptive_bitrate_alpha",
                "video.slice_stream.urgent_bitrate_cooldown_ms",
            ] {
                let (strings, _) = find_entry(&schema, path);
                assert!(
                    strings.get("help").is_some_and(|h| !h.trim().is_empty()),
                    "missing ZhCn help at `{path}`"
                );
            }
            let (slice_root_strings, _) = find_entry(&schema, "video.slice_stream");
            assert!(
                slice_root_strings
                    .get("notice")
                    .is_some_and(|n| !n.trim().is_empty()),
                "missing ZhCn notice at `video.slice_stream`"
            );
        }
    }

    #[test]
    fn test_settings_schema_follows_global_language() {
        let prev = alvr_common::i18n::language();

        alvr_common::i18n::set_language(alvr_common::Language::En);
        let en_schema = localized_settings_schema(session_settings_default());
        let (en_ncm, _) = find_entry(&en_schema, "connection.enable_usb_ncm");
        assert_eq!(
            en_ncm.get("display_name").map(String::as_str),
            Some("Enable USB NCM")
        );

        alvr_common::i18n::set_language(alvr_common::Language::ZhCn);
        let zh_schema = localized_settings_schema(session_settings_default());
        let (zh_video, _) = find_entry(&zh_schema, "video");
        assert_eq!(zh_video.get("display_name").map(String::as_str), Some("视频"));
        let (zh_ncm, _) = find_entry(&zh_schema, "connection.enable_usb_ncm");
        assert_eq!(
            zh_ncm.get("display_name").map(String::as_str),
            Some("启用 USB NCM")
        );

        alvr_common::i18n::set_language(prev);
    }

    #[test]
    fn test_session_migration_missing_language_defaults_to_system() {
        let mut legacy_json = json::to_value(SessionConfig::default()).unwrap();
        legacy_json["session_settings"]["extra"]
            .as_object_mut()
            .unwrap()
            .remove("language");

        let mut merged = SessionConfig::default();
        merged.merge_from_json(&legacy_json).unwrap();
        assert_eq!(merged.to_settings().extra.language, LanguageSetting::System);
    }

    #[test]
    fn test_session_migration_missing_nvenc_13_fields() {
        let mut legacy_json = json::to_value(SessionConfig::default()).unwrap();
        let nvenc_obj = legacy_json["session_settings"]["video"]["encoder_config"]["nvenc"]
            .as_object_mut()
            .unwrap();
        nvenc_obj.insert("enable_weighted_prediction".into(), json::json!(true));
        assert!(nvenc_obj.remove("enable_split_frame_encoding").is_some());
        assert!(nvenc_obj.remove("enable_unidirectional_b").is_some());

        let mut merged = SessionConfig::default();
        merged.merge_from_json(&legacy_json).unwrap();

        let nvenc_default = &merged.session_settings.video.encoder_config.nvenc;
        assert!(nvenc_default.enable_split_frame_encoding);
        assert!(!nvenc_default.enable_unidirectional_b);
        assert!(nvenc_default.enable_weighted_prediction);

        let nvenc_settings = merged.to_settings().video.encoder_config.nvenc;
        assert!(nvenc_settings.enable_split_frame_encoding);
        assert!(!nvenc_settings.enable_unidirectional_b);
        assert!(nvenc_settings.enable_weighted_prediction);

        // Explicit non-default values must also be preserved when present.
        let nvenc_obj = legacy_json["session_settings"]["video"]["encoder_config"]["nvenc"]
            .as_object_mut()
            .unwrap();
        nvenc_obj.insert("enable_split_frame_encoding".into(), json::json!(false));
        nvenc_obj.insert("enable_unidirectional_b".into(), json::json!(true));

        let mut overridden = SessionConfig::default();
        overridden.merge_from_json(&legacy_json).unwrap();
        let nvenc_overridden = overridden.to_settings().video.encoder_config.nvenc;
        assert!(!nvenc_overridden.enable_split_frame_encoding);
        assert!(nvenc_overridden.enable_unidirectional_b);
    }

    #[test]
    fn test_session_migration_legacy_foveation_parameters() {
        let mut legacy_json = json::to_value(SessionConfig::default()).unwrap();
        let content = &mut legacy_json["session_settings"]["video"]["foveated_encoding"]["content"];
        content.as_object_mut().unwrap().remove("algorithm");
        content["center_size"]["content"] = json::json!([0.5, 0.6]);
        content["center_shift"]["content"] = json::json!([-0.2, 0.3]);
        content["edge_ratio"]["content"] = json::json!([3.0, 6.0]);

        let mut session = SessionConfig::default();
        session.merge_from_json(&legacy_json).unwrap();

        let algorithm = &session.session_settings.video.foveated_encoding.content.algorithm;
        assert!(matches!(
            algorithm.variant,
            FoveatedEncodingAlgorithmDefaultVariant::AlvrFfr
        ));
        assert_eq!(algorithm.AlvrFfr.center_size.content, [0.5, 0.6]);
        assert_eq!(algorithm.AlvrFfr.center_shift.content, [-0.2, 0.3]);
        assert_eq!(algorithm.AlvrFfr.edge_ratio.content, [3.0, 6.0]);

        let settings = session.to_settings();
        let FoveatedEncodingAlgorithm::AlvrFfr(config) =
            &settings.video.foveated_encoding.as_option().unwrap().algorithm
        else {
            panic!("expected migrated ALVR FFR algorithm");
        };
        assert_eq!(config.center_size, [0.5, 0.6]);
        assert_eq!(config.center_shift, [-0.2, 0.3]);
        assert_eq!(config.edge_ratio, [3.0, 6.0]);
    }
}
