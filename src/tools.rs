//! The six MCP tools. Flat JSON schemas: no oneOf/anyOf/allOf, no $ref, no additionalProperties,
//! so Gemini (Antigravity), Claude and OpenAI (Codex) clients all accept them.

use serde_json::{Value, json};

use crate::steps::Op;

pub const TOOL_NAMES: [&str; 6] = ["target", "observe", "act", "vision", "net", "skill"];

pub fn list() -> Value {
    let has_detect = crate::vision::detect::model_installed();
    let vision_modes: Value = if has_detect {
        json!(["boxes", "ocr", "crop", "detect"])
    } else {
        json!(["boxes", "ocr", "crop"])
    };
    let vision_mode_desc = if has_detect {
        "boxes | ocr | crop (WebP/JPEG <=1280px) | detect (YOLO)"
    } else {
        "boxes | ocr | crop (WebP/JPEG <=1280px)"
    };
    let step_props = json!({
        "op": {"type": "string", "enum": Op::ALL},
        "target_id": {"type": "string"},
        "id": {"type": "integer"},
        "name": {"type": "string", "description": "Label (waits 2s)"},
        "x": {"type": "number", "description": "Px X / dx"},
        "y": {"type": "number", "description": "Px Y / dy (>0 down)"},
        "to_id": {"type": "integer"},
        "to_name": {"type": "string"},
        "to_x": {"type": "number", "description": "Drag/scroll X (or dx with key:rel)"},
        "to_y": {"type": "number", "description": "Drag/scroll Y (or dy)"},
        "path": {"type": "array", "description": "Polyline [[x,y],...]", "items": {"type": "array", "items": {"type": "number"}}},
        "text": {"type": "string", "description": "Text, option, path, URL|back|forward|reload, or read label"},
        "key": {"type": "string", "description": "key: Ctrl+S/Down*5/F1-24/Numpad*; type: clear|keys|gen_password|saved_password|paste_file|drop_file|Enter; click: mods|triple|back|forward|warp; drag: mods|rel; clipboard: paste"},
        "timeout_ms": {"type": "integer", "description": "Wait/drag ms (0=no settle)"},
        "expect": {"type": "string", "description": "text:,notext:,url:,title:,exists:<id>,gone:<id>,value:<id>=,changed,pixel_changed,pixel:x,y,w,h"},
        "if_text": {"type": "string", "description": "Run if text matches"},
        "if_not_text": {"type": "string", "description": "Skip if text matches"},
        "optional": {"type": "boolean", "description": "Skip on fail"},
        "repeat": {"type": "integer", "description": "1..25"},
        "until": {"type": "string", "description": "Stop repeat on expect"}
    });
    json!([
        {
            "name": "target",
            "description": "Targets: t* agent Chrome, u* user Chrome, c* app CDP, w* desktop, s* isolated.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["list", "open_url", "launch", "close", "isolate", "resize", "user", "attach_cdp", "vfocus", "vfocus_detach", "allow_captcha"], "description": "vfocus=opt-in w*; allow_captcha=after user approval"},
                    "target_id": {"type": "string", "description": "t1/u2/c3/w4/s5; isolate promotes desktop->child"},
                    "target_ids": {"type": "array", "items": {"type": "string"}},
                    "url": {"type": "string", "description": "open_url URL or attach_cdp 127.0.0.1:port"},
                    "urls": {"type": "array", "items": {"type": "string"}, "description": "<=12 URLs"},
                    "read": {"type": "boolean", "description": "Return initial observe"},
                    "browser": {"type": "string", "enum": ["agent", "user"], "description": "user=live Chrome; agent=hidden"},
                    "group": {"type": "string", "description": "Tab group title"},
                    "app": {"type": "string", "description": "exe, name, or AppUserModelID"},
                    "apps": {"type": "array", "items": {"type": "string"}, "description": "<=8 apps"},
                    "args": {"type": "string"},
                    "isolate": {"type": "string", "enum": ["desktop", "child", "none"], "description": "child=SendInput/hotkeys/drag/UWP/DX; desktop=hidden"},
                    "size": {"type": "string", "description": "\"WxH [mobile] [@2x]\" or reset"},
                    "filter": {"type": "string"}
                },
                "required": ["action"]
            }
        },
        {
            "name": "observe",
            "description": "Elements [id] role \"name\" =val (rev N); repeats return delta+errors. Skip after act.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_id": {"type": "string"},
                    "target_ids": {"type": "array", "items": {"type": "string"}, "description": "<=12 targets"},
                    "mode": {"type": "string", "enum": ["auto", "full", "all", "text", "layout", "console"], "description": "auto|full|all(+offscreen)|text|layout|console"},
                    "find": {"type": "string", "description": "Filter name/value (or text scope name/\"x,y\")"}
                },
                "required": []
            }
        },
        {
            "name": "act",
            "description": "Run steps without focus steal; returns delta, text, errors, downloads.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_id": {"type": "string"},
                    "rev": {"type": "integer", "description": "Guard id steps"},
                    "parallel": {"type": "boolean", "description": "Concurrent targets"},
                    "steps": {
                        "type": "array",
                        "description": "5-20 steps, e.g. [{\"op\":\"click\",\"name\":\"Sign in\"}]",
                        "items": {
                            "type": "object",
                            "properties": step_props,
                            "required": ["op"]
                        }
                    }
                },
                "required": ["steps"]
            }
        },
        {
            "name": "vision",
            "description": "Pixels for canvas/games/custom UI (target px for act x,y).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_id": {"type": "string"},
                    "mode": {"type": "string", "enum": vision_modes, "description": vision_mode_desc},
                    "region": {"type": "string", "description": "\"x,y,w,h\""}
                },
                "required": ["target_id", "mode"]
            }
        },
        {
            "name": "net",
            "description": "Tab network & downloads (allowlisted; non-GET confirms). Prefer fetch.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_id": {"type": "string"},
                    "action": {"type": "string", "enum": ["list", "get", "fetch", "downloads"], "description": "get=body of n; fetch=tab cookies"},
                    "n": {"type": "integer", "description": "Request index"},
                    "url": {"type": "string"},
                    "method": {"type": "string"},
                    "body": {"type": "string"},
                    "headers": {"type": "string", "description": "JSON object"},
                    "filter": {"type": "string"}
                },
                "required": ["target_id", "action"]
            }
        },
        {
            "name": "skill",
            "description": "Record/replay routes or BFS-navigate learned screens.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["record", "save", "cancel", "run", "goto", "list", "show", "delete"], "description": "goto=BFS to learned screen"},
                    "name": {"type": "string", "description": "Skill name, or goto screen title/url"},
                    "target_id": {"type": "string"},
                    "params": {"type": "string", "description": "JSON for run, or names for save"}
                },
                "required": ["action"]
            }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walk(v: &Value, path: &str, bad: &mut Vec<String>) {
        match v {
            Value::Object(m) => {
                for (k, x) in m {
                    if ["oneOf", "anyOf", "allOf", "$ref", "additionalProperties", "$schema", "const"].contains(&k.as_str()) {
                        bad.push(format!("{path}.{k}"));
                    }
                    walk(x, &format!("{path}.{k}"), bad);
                }
            }
            Value::Array(a) => {
                for (i, x) in a.iter().enumerate() {
                    walk(x, &format!("{path}[{i}]"), bad);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn schemas_are_flat_and_portable() {
        let tools = list();
        let mut bad = Vec::new();
        walk(&tools, "", &mut bad);
        assert!(bad.is_empty(), "{bad:?}");
    }

    #[test]
    fn exactly_six_tools_in_order() {
        let tools = list();
        let names: Vec<&str> = tools.as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, TOOL_NAMES);
    }

    #[test]
    fn every_required_field_is_declared() {
        for t in list().as_array().unwrap() {
            let s = &t["inputSchema"];
            assert_eq!(s["type"], "object");
            for r in s["required"].as_array().unwrap() {
                assert!(s["properties"].get(r.as_str().unwrap()).is_some(), "{}: {r}", t["name"]);
            }
        }
    }

    #[test]
    fn schemas_fit_the_token_budget() {
        // Conservative estimate: 1 token per 3 bytes of compact JSON.
        let bytes = serde_json::to_string(&list()).unwrap().len();
        assert!(bytes / 3 <= 1800, "schemas ~{} tokens ({bytes} bytes)", bytes / 3);
    }
}
