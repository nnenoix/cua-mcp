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
    let vision_desc = if has_detect {
        "Pixels, for canvas, games and custom-drawn UI. mode: boxes (UI boxes) | ocr (text lines) | crop (WebP/JPEG image of region, up to 1280px) | detect (ML icon detector). Coordinates are target pixels; click with act x,y. region: \"x,y,w,h\"."
    } else {
        "Pixels, for canvas, games, visual checks and custom-drawn UI. mode: boxes (UI boxes) | ocr (text lines) | crop (crisp WebP/JPEG image of region, up to 1280px). Coordinates are target pixels; click with act x,y. region: \"x,y,w,h\"."
    };
    json!([
        {
            "name": "target",
            "description": "Manage targets: tabs (t1), desktop windows (w2), isolated windows (s3), user browser tabs (u4), local Electron/CEF CDP apps (c5). action: list (filter?) | open_url (url or urls[]; read: true; browser: user) | launch (app, args) | close (target_id or target_ids[]) | isolate (app, args, isolate; or target_id to promote to child) | resize (target_id, size: \"WxH [mobile] [@2x]\" | \"reset\") | user (connect user browser) | attach_cdp (url?: \"127.0.0.1:port\" or auto) | vfocus / vfocus_detach (target_id: opt-in virtual focus on unprotected WinSta0 app) | allow_captcha (enable CAPTCHA clicks for this session only, strictly after explicit user approval in chat).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["list", "open_url", "launch", "close", "isolate", "resize", "user", "attach_cdp", "vfocus", "vfocus_detach", "allow_captcha"]},
                    "target_id": {"type": "string"},
                    "target_ids": {"type": "array", "items": {"type": "string"}},
                    "url": {"type": "string"},
                    "urls": {"type": "array", "items": {"type": "string"}},
                    "read": {"type": "boolean"},
                    "browser": {"type": "string", "enum": ["agent", "user"]},
                    "app": {"type": "string", "description": "exe path, name, or AppUserModelID"},
                    "args": {"type": "string"},
                    "isolate": {"type": "string", "enum": ["desktop", "child", "none"]},
                    "size": {"type": "string"},
                    "filter": {"type": "string"}
                },
                "required": ["action"]
            }
        },
        {
            "name": "observe",
            "description": "Interactive elements of a target as lines: [id] role \"name\" =value flags. First call lists all visible elements with rev N; later calls return only changes (+added, ~changed, -removed) plus any new page errors. mode: auto | full | all (include offscreen) | text (visible text) | layout (overlap/clipping/occlusion check) | console (errors, warnings, failed HTTP). find: filter by name/value.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_id": {"type": "string"},
                    "mode": {"type": "string", "enum": ["auto", "full", "all", "text", "layout", "console"]},
                    "find": {"type": "string"}
                },
                "required": ["target_id"]
            }
        },
        {
            "name": "act",
            "description": "Run steps without stealing focus; returns changes, new text, errors, downloads. Step: op, id/name/x,y (drag dest or pixel-scroll delta: to_id/to_name/to_x,to_y), text, key (click: mods/triple/back/forward; type: keys/clear/gen_password/saved_password/paste_file/drop_file/Enter; key: chords/seqs/key*N, F1-F24, Numpad*, Media*, L/R mods; scroll: Ctrl zoom; clipboard: paste), timeout_ms (or smooth drag ms), expect. ops: click, dblclick, rclick, mclick, hover, drag, mouse_down, mouse_up, type, key, key_down, key_up, scroll, select, navigate (url|back|forward|reload), wait_for, assert, read, clipboard. expect: text:, notext:, url:, title:, exists:<id>, gone:<id>, value:<id>=, changed, pixel_changed, pixel:x,y,w,h.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_id": {"type": "string"},
                    "rev": {"type": "integer"},
                    "steps": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "op": {"type": "string", "enum": Op::ALL},
                                "id": {"type": "integer"},
                                "name": {"type": "string"},
                                "x": {"type": "number"},
                                "y": {"type": "number"},
                                "to_id": {"type": "integer"},
                                "to_name": {"type": "string"},
                                "to_x": {"type": "number"},
                                "to_y": {"type": "number"},
                                "text": {"type": "string"},
                                "key": {"type": "string"},
                                "timeout_ms": {"type": "integer"},
                                "expect": {"type": "string"}
                            },
                            "required": ["op"]
                        }
                    }
                },
                "required": ["target_id", "steps"]
            }
        },
        {
            "name": "vision",
            "description": vision_desc,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_id": {"type": "string"},
                    "mode": {"type": "string", "enum": vision_modes},
                    "region": {"type": "string"}
                },
                "required": ["target_id", "mode"]
            }
        },
        {
            "name": "net",
            "description": "Network & downloads of a browser tab. action: list (recent requests, filter?) | get (body of request n) | fetch (url, method, body, headers JSON; uses tab cookies) | downloads (list downloaded files). Only allowlisted domains; non-GET needs user confirmation.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_id": {"type": "string"},
                    "action": {"type": "string", "enum": ["list", "get", "fetch", "downloads"]},
                    "n": {"type": "integer"},
                    "url": {"type": "string"},
                    "method": {"type": "string"},
                    "body": {"type": "string"},
                    "headers": {"type": "string"},
                    "filter": {"type": "string"}
                },
                "required": ["target_id", "action"]
            }
        },
        {
            "name": "skill",
            "description": "Record a multi-target route once, replay for free. action: record (target_id?; tracks all targets acted on) | save (name, params?) | cancel | run (name, target_id?, params JSON) | list | show (name) | delete (name). Supports {{var}} capture from read/clipboard, if_text/if_not_text guards and optional steps.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["record", "save", "cancel", "run", "list", "show", "delete"]},
                    "name": {"type": "string"},
                    "target_id": {"type": "string"},
                    "params": {"type": "string"}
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
