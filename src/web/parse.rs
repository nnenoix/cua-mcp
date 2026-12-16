//! One isolated read per document tree. Same-origin frames are already included by roots().
use super::{T_CALL, WebDriver, js_str, parse_frame_key};
use crate::engine::{ParseView, Pointer};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::Duration;

pub(super) fn decode(value: Value) -> Result<ParseView, String> {
    serde_json::from_value(value).map_err(|e| format!("invalid parse result: {e}"))
}

fn extend(rows: &mut Vec<Value>, incoming: Vec<Value>, links: bool) {
    if links {
        let mut seen: HashSet<_> = rows.iter().map(|v| v["href"].clone()).collect();
        rows.extend(incoming.into_iter().filter(|v| seen.insert(v["href"].clone())));
    } else {
        rows.extend(incoming);
    }
}

pub(super) fn merge(main: &mut ParseView, child: ParseView, fid: &str, query: &str) {
    if child.score > main.score {
        main.score = child.score;
        main.scroller = child.scroller.map(|k| format!("f:{fid}:{k}"));
    }
    main.keys.extend(child.keys.into_iter().map(|k| format!("f:{fid}:{k}")));
    match (&mut main.data, child.data) {
        (Value::Array(a), Value::Array(b)) => extend(a, b, query == "links" || query.starts_with("links:")),
        (Value::Object(a), Value::Object(b)) => {
            let mut frame = serde_json::Map::new();
            for (k, v) in b {
                match (a.get_mut(&k), v) {
                    (Some(Value::Array(rows)), Value::Array(values)) => extend(rows, values, k == "links"),
                    (_, scalar) => { frame.insert(k, scalar); }
                }
            }
            if let Value::Array(frames) = a.entry("frames").or_insert_with(|| json!([])) {
                frames.push(Value::Object(frame));
            }
        }
        _ => {}
    }
}

impl WebDriver {
    fn parse_frame_ids(&self, handle: &str) -> Result<Vec<String>, String> {
        let (cdp, sid, ps) = self.attach(handle)?;
        if ps.data.lock().unwrap().frames_dirty {
            self.sync_inproc_subframes(&cdp, &sid, &ps);
        }
        let mut ids: Vec<_> = ps.data.lock().unwrap().subframes.keys().cloned().collect();
        ids.sort();
        Ok(ids)
    }

    pub(super) fn parse_frames(&self, handle: &str, query: &str) -> Result<ParseView, String> {
        self.sync_closed_shadows(handle, true);
        let expr = format!("__cua.parse({},true)", js_str(query));
        let mut main = decode(self.eval(handle, &expr, false, T_CALL)?)?;
        for fid in self.parse_frame_ids(handle)? {
            if crate::workers::is_cancelled() { return Err("request cancelled".into()); }
            // A detached or sandboxed ad frame should not discard the rest of the page.
            if let Ok(child) = self.eval_subframe(handle, &fid, &expr, false, Duration::from_millis(1500)).and_then(decode) {
                merge(&mut main, child, &fid, query);
            }
        }
        Ok(main)
    }

    pub(super) fn scroll_parse_view(&self, handle: &str, at: Option<&Pointer>, up: bool) -> Result<bool, String> {
        let mut frame = None;
        let args = match at {
            Some(Pointer::Key(k)) => match parse_frame_key(k) {
                Some((fid, key)) => {
                    frame = Some(fid.to_owned());
                    json!([key, null, null, up])
                }
                None => json!([k, null, null, up]),
            },
            Some(Pointer::Pixel(x, y)) => {
                let (mut x, mut y) = self.view(handle)?.css(*x, *y);
                let (cdp, sid, _) = self.attach(handle)?;
                for fid in self.parse_frame_ids(handle)? {
                    if let Some((ox, oy, w, h)) = self.subframe_box(&cdp, &sid, &fid)
                        && (ox..ox+w).contains(&x) && (oy..oy+h).contains(&y)
                    {
                        x -= ox;
                        y -= oy;
                        frame = Some(fid);
                        break;
                    }
                }
                json!([null, x, y, up])
            }
            None => json!([null, null, null, up]),
        };
        let expr = format!("__cua.parseScroll(...{args})");
        let v = match frame {
            Some(fid) => self.eval_subframe(handle, &fid, &expr, false, T_CALL)?,
            None => self.eval(handle, &expr, false, T_CALL)?,
        };
        v.as_bool().ok_or_else(|| "missing scroll result".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_uses_only_isolated_contexts_and_scopes_scroll_to_the_frame() {
        use crate::engine::Driver;
        use tungstenite::Message;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done, hold) = std::sync::mpsc::channel();
        let query = r#"a[title="foo"] | url=@href"#;
        let peer = std::thread::spawn(move || {
            let stream = listener.accept().unwrap().0;
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let mut reads = Vec::new();
            loop {
                let msg = ws.read().unwrap();
                let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
                let params = &req["params"];
                let method = req["method"].as_str().unwrap();
                let mut finished = false;
                let result = match method {
                    "Target.attachToTarget" => json!({"sessionId":"s"}),
                    "Target.setAutoAttach" => {
                        let event = json!({"method":"Target.attachedToTarget","sessionId":"s","params":{
                            "sessionId":"oop","targetInfo":{"targetId":"child","type":"iframe","url":"https://b.test/"}
                        }});
                        ws.send(Message::text(event.to_string())).unwrap();
                        json!({})
                    }
                    "Page.getFrameTree" => json!({"frameTree":{"frame":{"id":"main","url":"https://a.test/"},
                        "childFrames":[{"frame":{"id":"child","url":"https://b.test/"}}]}}),
                    "Page.createIsolatedWorld" => {
                        assert_eq!(params["worldName"], "");
                        json!({"executionContextId": if params["frameId"] == "main" { 11 } else { 22 }})
                    }
                    "Runtime.enable" => panic!("parse must not require Runtime.enable"),
                    "Runtime.evaluate" => {
                        let ctx = params["contextId"].as_i64().unwrap();
                        assert_eq!(ctx, if req["sessionId"] == "s" { 11 } else { 22 });
                        let expr = params["expression"].as_str().unwrap();
                        if expr == super::super::AGENT_JS {
                            json!({"result":{"value":"installed"}})
                        } else if expr.starts_with("__cua.parseScroll") {
                            assert_eq!(ctx, 22);
                            assert_eq!(expr, r#"__cua.parseScroll(...["panel",null,null,true])"#);
                            finished = true;
                            json!({"result":{"value":true}})
                        } else {
                            assert_eq!(expr, format!("__cua.parse({},true)", js_str(query)));
                            reads.push(ctx);
                            json!({"result":{"value":{"data":[{"url":ctx}],"keys":["id:1"],"score":ctx,"scroller":"panel"}}})
                        }
                    }
                    _ => json!({}),
                };
                ws.send(Message::text(json!({"id":req["id"],"result":result}).to_string())).unwrap();
                if finished { break; }
            }
            assert_eq!(reads, [11,22]);
            let _ = hold.recv_timeout(Duration::from_secs(3));
        });
        let driver = WebDriver::app_cdp(crate::config::Config::default(), port, "/test".into()).unwrap();
        let view = driver.parse("7", query).unwrap();
        assert_eq!(view.data, json!([{"url":11},{"url":22}]));
        assert_eq!(view.scroller.as_deref(), Some("f:child:panel"));
        assert!(driver.parse_scroll("7", Some(&Pointer::Key(view.scroller.unwrap())), true).unwrap());
        done.send(()).unwrap();
        peer.join().unwrap();
    }

    #[test]
    fn child_frame_records_keep_their_own_keys_and_page_metadata() {
        let mut main = decode(json!({"data":{"title":"page","links":[{"href":"a"}],"items":[{"x":1}]},"keys":["id:7"]})).unwrap();
        let other = decode(json!({"data":{"title":"frame","links":[{"href":"a"},{"href":"b"}],"items":[{"x":2}]},
            "keys":["id:7"], "scroller":"panel", "score":10})).unwrap();
        merge(&mut main, other, "123", "auto");
        assert_eq!(main.data, json!({"title":"page","links":[{"href":"a"},{"href":"b"}],"items":[{"x":1},{"x":2}],"frames":[{"title":"frame"}]}));
        assert_eq!(main.keys, ["id:7", "f:123:id:7"]);
        assert_eq!(main.scroller.as_deref(), Some("f:123:panel"));
    }
}
