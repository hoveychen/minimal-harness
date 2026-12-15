//! A conversation ([`Msg`]s) as JSON, for `session/history` and resume. The format is the dsh-like
//! harness's (`role` user / assistant / tool / system; blocks typed text / reasoning / tool_call),
//! so any harness's exported history reads back in any other.

use crate::json::Json;
use crate::msg::{Block, Image, Msg, Part};

pub fn parts_to_json(ps: &[Part]) -> Vec<Json> {
    ps.iter()
        .map(|p| match p {
            Part::Text(t) => Json::obj().with("type", "text").with("text", t.as_str()),
            Part::Image(im) => Json::obj().with("type", "image").with("media_type", im.media_type.as_str()).with("data", im.data.as_str()),
        })
        .collect()
}

pub fn parts_from_json(j: &Json) -> Vec<Part> {
    let s = |o: &Json, k: &str| o.str(k).unwrap_or("").to_string();
    j.as_arr()
        .map(|a| a.as_slice())
        .unwrap_or(&[])
        .iter()
        .map(|p| match p.str("type").unwrap_or("") {
            "image" => Part::Image(Image { media_type: s(p, "media_type"), data: s(p, "data") }),
            _ => Part::Text(s(p, "text")),
        })
        .collect()
}

fn block_to_json(b: &Block) -> Json {
    match b {
        Block::Text(t) => Json::obj().with("type", "text").with("text", t.as_str()),
        Block::Reasoning { text, sig } => {
            let mut o = Json::obj().with("type", "reasoning").with("text", text.as_str());
            if let Some(s) = sig {
                o.set("sig", s.as_str());
            }
            o
        }
        Block::ToolCall { id, name, args } => Json::obj().with("type", "tool_call").with("id", id.as_str()).with("name", name.as_str()).with("args", args.as_str()),
    }
}

pub fn to_json(h: &[Msg]) -> Json {
    Json::Arr(
        h.iter()
            .map(|m| match m {
                Msg::User(t) => Json::obj().with("role", "user").with("texts", t.iter().map(|s| Json::from(s.as_str())).collect::<Vec<_>>()),
                Msg::UserParts(ps) => Json::obj().with("role", "user").with("parts", parts_to_json(ps)),
                Msg::Tool { id, content, is_error, parts } => {
                    let mut o = Json::obj().with("role", "tool").with("id", id.as_str()).with("content", content.as_str()).with("is_error", *is_error);
                    if !parts.is_empty() {
                        o.set("parts", parts_to_json(parts));
                    }
                    o
                }
                Msg::System(t) => Json::obj().with("role", "system").with("text", t.as_str()),
                Msg::Assistant(bs) => Json::obj().with("role", "assistant").with("blocks", bs.iter().map(block_to_json).collect::<Vec<_>>()),
            })
            .collect(),
    )
}

pub fn from_json(j: &Json) -> Vec<Msg> {
    let s = |o: &Json, k: &str| o.str(k).unwrap_or("").to_string();
    let arr = |o: &Json, k: &str| o.get(k).and_then(|b| b.as_arr()).map(|a| a.to_vec()).unwrap_or_default();
    j.as_arr()
        .map(|a| a.as_slice())
        .unwrap_or(&[])
        .iter()
        .map(|m| match m.str("role").unwrap_or("") {
            "tool" => Msg::Tool { id: s(m, "id"), content: s(m, "content"), is_error: m.get("is_error").and_then(|b| b.as_bool()).unwrap_or(false), parts: m.get("parts").map(parts_from_json).unwrap_or_default() },
            "system" => Msg::System(s(m, "text")),
            "assistant" => Msg::Assistant(
                arr(m, "blocks")
                    .iter()
                    .map(|b| match b.str("type").unwrap_or("") {
                        "reasoning" => Block::Reasoning { text: s(b, "text"), sig: b.str("sig").map(|x| x.to_string()) },
                        "tool_call" => Block::ToolCall { id: s(b, "id"), name: s(b, "name"), args: s(b, "args") },
                        _ => Block::Text(s(b, "text")),
                    })
                    .collect(),
            ),
            "user" if m.get("parts").is_some() => Msg::UserParts(parts_from_json(m.get("parts").unwrap())),
            _ => Msg::User(arr(m, "texts").iter().filter_map(|x| x.as_str().map(|y| y.to_string())).collect()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let h = vec![
            Msg::User(vec!["a".into(), "b".into()]),
            Msg::UserParts(vec![Part::Text("t".into()), Part::Image(Image { media_type: "image/png".into(), data: "AA==".into() })]),
            Msg::Assistant(vec![Block::Reasoning { text: String::new(), sig: Some("S".into()) }, Block::Text("x".into()), Block::ToolCall { id: "1".into(), name: "n".into(), args: "{}".into() }]),
            Msg::Tool { id: "1".into(), content: "out".into(), is_error: true, parts: vec![] },
            Msg::System("sys".into()),
        ];
        let j = to_json(&h);
        assert_eq!(to_json(&from_json(&j)).to_string(), j.to_string());
    }
}
