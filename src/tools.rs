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
    json!([
        {
            "name": "target",
            "description": "Manage targets: t* (agent Chrome), u* (user Chrome), c* (Electron/CEF CDP), w* (desktop windows), s* (isolated apps).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["list", "open_url", "launch", "close", "isolate", "resize", "user", "attach_cdp", "vfocus", "vfocus_detach", "allow_captcha"], "description": "close=own targets; vfocus=opt-in non-game w*; allow_captcha=only after user says yes in chat"},
                    "target_id": {"type": "string", "description": "t1/u2/c3/w4/s5; with isolate, promotes unmutated desktop target to child"},
                    "target_ids": {"type": "array", "items": {"type": "string"}},
                    "url": {"type": "string", "description": "open_url URL, or attach_cdp 127.0.0.1:port (omit=auto)"},
                    "urls": {"type": "array", "items": {"type": "string"}, "description": "Up to 12 parallel URLs"},
                    "read": {"type": "boolean", "description": "Return initial observe"},
                    "browser": {"type": "string", "enum": ["agent", "user"], "description": "user=logged-in Chrome tab; agent=hidden Chrome"},
                    "app": {"type": "string", "description": "exe path, name, or AppUserModelID"},
                    "args": {"type": "string"},
                    "isolate": {"type": "string", "enum": ["desktop", "child", "none"], "description": "child=real SendInput/hotkeys/drag/clipboard/UWP/DX; desktop=hidden"},
                    "size": {"type": "string", "description": "\"WxH [mobile] [@2x]\" or \"reset\""},
                    "filter": {"type": "string"}
                },
                "required": ["action"]
            }
        },
        {
            "name": "observe",
            "description": "List visible elements as [id] role \"name\" =value flags (rev N); later calls return delta (+/~/-) and errors. Skip right after act.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_id": {"type": "string"},
                    "mode": {"type": "string", "enum": ["auto", "full", "all", "text", "layout", "console"], "description": "auto (delta) | full | all (+offscreen) | text | layout (clip/overlap) | console (errors/HTTP)"},
                    "find": {"type": "string", "description": "Filter by name/value"}
                },
                "required": ["target_id"]
            }
        },
        {
            "name": "act",
            "description": "Run sequential steps without stealing focus; stops on first error, returns delta, new text, errors, downloads.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target_id": {"type": "string"},
                    "rev": {"type": "integer", "description": "Observe rev to guard id steps"},
                    "steps": {
                        "type": "array",
                        "description": "5-15 steps. Ex: [{\"op\":\"type\",\"name\":\"Email\",\"text\":\"a@b.com\",\"key\":\"clear+Tab\"},{\"op\":\"click\",\"name\":\"Sign in\",\"expect\":\"text:Welcome\"}]",
                        "items": {
                            "type": "object",
                            "properties": {
                                "op": {"type": "string", "enum": Op::ALL},
                                "id": {"type": "integer", "description": "Observe id (valid until re-render)"},
                                "name": {"type": "string", "description": "Label resolved at step time (waits 2s; survives screens)"},
                                "x": {"type": "number", "description": "Client px X or wheel dx"},
                                "y": {"type": "number", "description": "Client px Y or wheel dy (>0 down)"},
                                "to_id": {"type": "integer"},
                                "to_name": {"type": "string"},
                                "to_x": {"type": "number", "description": "Drag dest X or scroll dx"},
                                "to_y": {"type": "number", "description": "Drag dest Y or scroll dy"},
                                "text": {"type": "string", "description": "Type text, select option, file path, navigate URL|back|forward|reload, or read label"},
                                "key": {"type": "string", "description": "key: chords/seqs/key*N (Ctrl+S, Down*5, F1-F24, Numpad*); type: clear|keys|gen_password|saved_password|paste_file|drop_file|Enter; click: mods|triple|back|forward; scroll: Ctrl; clipboard: paste"},
                                "timeout_ms": {"type": "integer", "description": "Wait ms (or smooth drag ms)"},
                                "expect": {"type": "string", "description": "text:, notext:, url:, title:, exists:<id>, gone:<id>, value:<id>=, changed, pixel_changed, pixel:x,y,w,h"}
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
            "description": "Pixels for canvas, games, custom UI and visual checks (target px for act x,y).",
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
            "description": "Tab network & downloads (allowlisted; non-GET confirms). Prefer fetch over pagination.",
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
