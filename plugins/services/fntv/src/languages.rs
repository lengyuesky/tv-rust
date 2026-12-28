use serde_json::{Value, json};

// 客户端用 language 查字典，title 单独展示。包含 ISO 639-2 的术语码和书目码，
// 以及媒体文件常见的普通话、粤语等三字母标签。
const LANGUAGES: &[(&str, &[&str])] = &[
    ("中文", &["zh", "zho", "chi"]),
    ("普通话", &["cmn"]),
    ("粤语", &["yue"]),
    ("闽南语", &["nan"]),
    ("吴语", &["wuu"]),
    ("客家话", &["hak"]),
    ("英语", &["en", "eng"]),
    ("日语", &["ja", "jpn"]),
    ("韩语", &["ko", "kor"]),
    ("法语", &["fr", "fra", "fre"]),
    ("德语", &["de", "deu", "ger"]),
    ("俄语", &["ru", "rus"]),
    ("意大利语", &["it", "ita"]),
    ("西班牙语", &["es", "spa"]),
    ("葡萄牙语", &["pt", "por"]),
    ("泰语", &["th", "tha"]),
    ("越南语", &["vi", "vie"]),
    ("高棉语", &["km", "khm"]),
    ("老挝语", &["lo", "lao"]),
    ("缅甸语", &["my", "mya", "bur"]),
    ("马来语", &["ms", "msa", "may"]),
    ("印度尼西亚语", &["id", "ind"]),
    ("菲律宾语", &["fil"]),
    ("他加禄语", &["tl", "tgl"]),
    ("藏语", &["bo", "bod", "tib"]),
    ("蒙古语", &["mn", "mon"]),
    ("维吾尔语", &["ug", "uig"]),
    ("印地语", &["hi", "hin"]),
    ("乌尔都语", &["ur", "urd"]),
    ("孟加拉语", &["bn", "ben"]),
    ("泰米尔语", &["ta", "tam"]),
    ("泰卢固语", &["te", "tel"]),
    ("马拉雅拉姆语", &["ml", "mal"]),
    ("卡纳达语", &["kn", "kan"]),
    ("马拉地语", &["mr", "mar"]),
    ("旁遮普语", &["pa", "pan"]),
    ("阿拉伯语", &["ar", "ara"]),
    ("希伯来语", &["he", "heb"]),
    ("波斯语", &["fa", "fas", "per"]),
    ("土耳其语", &["tr", "tur"]),
    ("希腊语", &["el", "ell", "gre"]),
    ("荷兰语", &["nl", "nld", "dut"]),
    ("丹麦语", &["da", "dan"]),
    ("瑞典语", &["sv", "swe"]),
    ("挪威语", &["no", "nor"]),
    ("芬兰语", &["fi", "fin"]),
    ("冰岛语", &["is", "isl", "ice"]),
    ("波兰语", &["pl", "pol"]),
    ("捷克语", &["cs", "ces", "cze"]),
    ("斯洛伐克语", &["sk", "slk", "slo"]),
    ("罗马尼亚语", &["ro", "ron", "rum"]),
    ("匈牙利语", &["hu", "hun"]),
    ("乌克兰语", &["uk", "ukr"]),
    ("保加利亚语", &["bg", "bul"]),
    ("塞尔维亚语", &["sr", "srp"]),
    ("克罗地亚语", &["hr", "hrv"]),
    ("斯洛文尼亚语", &["sl", "slv"]),
    ("加泰罗尼亚语", &["ca", "cat"]),
    ("拉丁语", &["la", "lat"]),
    ("多语种", &["mul"]),
    ("无语言内容", &["zxx"]),
    ("未标注", &["und"]),
];

pub(super) fn table(code_length: usize) -> Value {
    let mut table = Vec::new();
    for &(name, codes) in LANGUAGES {
        for &code in codes {
            if code.len() == code_length {
                table.push(json!({"key": code, "value": name}));
            }
        }
    }
    Value::Array(table)
}

#[cfg(test)]
mod tests {
    use crate::{Method, NativeAction, Value, render, route};
    use serde_json::json;

    #[test]
    fn track_language_tags_use_authenticated_key_value_lists() {
        for (path, length, cases) in [
            (
                "/v/api/v1/tag/iso6391",
                2,
                [("zh", "中文"), ("en", "英语"), ("ja", "日语")],
            ),
            (
                "/v/api/v1/tag/iso6392",
                3,
                [("zho", "中文"), ("chi", "中文"), ("eng", "英语")],
            ),
        ] {
            let action = route(&Method::GET, path);
            assert_eq!(action, NativeAction::Identify);
            let value = render(action, path, Value::Null).unwrap();
            let tags = value.as_array().unwrap();
            assert!(tags.iter().all(|tag| {
                tag["key"].as_str().is_some_and(|key| key.len() == length)
                    && tag["value"].is_string()
            }));
            for (code, name) in cases {
                assert!(
                    tags.iter()
                        .any(|tag| tag == &json!({"key":code,"value":name}))
                );
            }
        }
    }
}
