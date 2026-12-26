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
        "crop default 1280; detect=YOLO"
    } else {
        "crop default 1280"
    };
    let step_props = json!({
        "op": {"type": "string", "enum": Op::ALL},
        "target_id": {"type": "string"},
        "id": {"type": "integer"},
        "name": {"type": "string", "description": "Label (waits 2s)"},
        "x": {"type": "number"},
        "y": {"type": "number"},
        "to_id": {"type": "integer"},
        "to_name": {"type": "string"},
        "to_x": {"type": "number", "description": "Dest X/dx (key:rel)"},
        "to_y": {"type": "number", "description": "Dest Y/dy"},
        "path": {"type": "array", "description": "[[x,y],...]", "items": {"type": "array", "items": {"type": "number"}}},
        "text": {"type": "string", "description": "Text/path/URL/var/JS; parse query"},
        "key": {"type": "string", "description": "Chords/Down*5; type: clear|keys|gen_password|saved_password|paste_file|drop_file|Enter; click: mods|triple|back|forward|warp; drag: rel; clipboard: paste"},
        "timeout_ms": {"type": "integer"},
        "expect": {"type": "string", "description": "text:|notext:|url:|title:|exists:id|gone:id|value:id=|changed|pixel_changed|pixel:x,y,w,h"},
        "if_text": {"type": "string"},
        "if_not_text": {"type": "string"},
        "optional": {"type": "boolean"},
        "repeat": {"type": "integer", "description": "1..25"},
        "until": {"type": "string", "description": "Stop expect"}
    });
    json!([
        {
            "name": "target",
            "description": "t* tabs, u* Chrome, c* CDP, w* windows, s* isolated",
            "annotations": {"readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true},
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["list", "open_url", "launch", "close", "isolate", "resize", "user", "attach_cdp", "vfocus", "vfocus_detach", "allow_captcha"], "description": "vfocus=w*; allow_captcha=after user ok"},
                    "target_id": {"type": "string", "description": "isolate: desktop->child; attach_cdp: w*/s*"},
                    "target_ids": {"type": "array", "items": {"type": "string"}},
                    "url": {"type": "string", "description": "URL or 127.0.0.1:port"},
                    "urls": {"type": "array", "items": {"type": "string"}, "description": "<=12"},
                    "read": {"type": "boolean"},
                    "browser": {"type": "string", "enum": ["agent", "user"], "description": "user=live Chrome"},
                    "group": {"type": "string"},
                    "app": {"type": "string", "description": "exe/name/AppID"},
                    "apps": {"type": "array", "items": {"type": "string"}, "description": "<=8"},
                    "args": {"type": "string"},
                    "isolate": {"type": "string", "enum": ["desktop", "child", "none"], "description": "child=SendInput/UWP/DX"},
                    "size": {"type": "string", "description": "WxH [mobile] [@2x] | reset"},
                    "filter": {"type": "string"}
                },
                "required": ["action"]
            }
        },
        {
            "name": "observe",
            "description": "UI [id] role/name/value, delta or parse JSON",
            "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false},
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_id": {"type": "string"},
                    "target_ids": {"type": "array", "items": {"type": "string"}, "description": "<=12"},
                    "mode": {"type": "string", "enum": ["auto", "full", "all", "text", "layout", "console", "styles", "parse"]},
                    "find": {"type": "string", "description": "Filter/scope; parse: auto, links[:filter], tables[:CSS], meta, json, media[:filter], items, CSS or row | field=sel@attr,..."}
                },
                "required": []
            }
        },
        {
            "name": "act",
            "description": "Background steps. parse: text=find query (items), repeat pages, key up/down, timeout_ms settle.",
            "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": true},
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_id": {"type": "string"},
                    "rev": {"type": "integer", "description": "Guard id steps"},
                    "parallel": {"type": "boolean"},
                    "steps": {
                        "type": "array",
                        "description": "Batch 5-20 steps",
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
            "description": "Canvas/game pixels (target px for act x,y).",
            "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false},
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_id": {"type": "string"},
                    "mode": {"type": "string", "enum": vision_modes, "description": vision_mode_desc},
                    "max_side": {"type": "integer", "description": "256..1920"},
                    "region": {"type": "string", "description": "x,y,w,h"}
                },
                "required": ["target_id", "mode"]
            }
        },
        {
            "name": "net",
            "description": "Network. get filter: term|json; block/mock/cookies",
            "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": true},
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_id": {"type": "string"},
                    "action": {"type": "string", "enum": ["list", "get", "fetch", "downloads", "block", "mock", "cookies"]},
                    "n": {"type": "integer", "description": "Index/status"},
                    "url": {"type": "string"},
                    "method": {"type": "string"},
                    "body": {"type": "string"},
                    "headers": {"type": "string", "description": "JSON"},
                    "filter": {"type": "string"}
                },
                "required": ["target_id", "action"]
            }
        },
        {
            "name": "skill",
            "description": "Record/replay UI routes or BFS goto.",
            "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": true},
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["record", "save", "cancel", "run", "goto", "list", "show", "delete"]},
                    "name": {"type": "string", "description": "Skill or screen"},
                    "target_id": {"type": "string"},
                    "params": {"type": "string", "description": "JSON or param names"}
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
    fn parse_is_read_only_on_observe_and_advertised_on_act() {
        let tools = list();
        assert_eq!(tools[1]["annotations"]["readOnlyHint"], true);
        let observe = &tools[1]["inputSchema"]["properties"];
        let step = &tools[2]["inputSchema"]["properties"]["steps"]["items"]["properties"];
        for values in [&observe["mode"]["enum"], &step["op"]["enum"]] {
            assert!(values.as_array().unwrap().iter().any(|v| v == "parse"));
        }
    }

    #[test]
    fn schemas_fit_the_token_budget() {
        // Conservative estimate: 1 token per 3 bytes of compact JSON.
        let bytes = serde_json::to_string(&list()).unwrap().len();
        eprintln!("MCP schemas: {bytes} bytes, ~{} tokens", bytes / 3);
        assert!(bytes <= 5400, "schemas ~{} tokens ({bytes} bytes)", bytes / 3);
    }

    #[test]
    fn every_tool_declares_all_four_boolean_mcp_annotations() {
        for t in list().as_array().unwrap() {
            let name = t["name"].as_str().unwrap();
            let ann = t["annotations"].as_object().unwrap_or_else(|| panic!("{name}: missing annotations"));
            for k in ["readOnlyHint", "destructiveHint", "idempotentHint", "openWorldHint"] {
                assert!(ann.get(k).is_some_and(Value::is_boolean), "{name}: {k} must be an explicit boolean");
            }
            if ann["readOnlyHint"].as_bool() == Some(true) {
                assert_eq!(ann["destructiveHint"].as_bool(), Some(false), "{name}: read-only tool cannot be destructive");
            }
        }
    }
}
