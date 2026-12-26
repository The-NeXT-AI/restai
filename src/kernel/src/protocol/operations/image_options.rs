//! Only translate dimensions with a documented, exact resolution.
use super::{
    Format,
    convert::{fields, unsupported},
};
use crate::{Error, Result};
use serde_json::{Value, json};

// The 1K and 2K tables are model-specific even for the same aspect ratio.
// Only include dimensions inside GPT Image's edge, pixel and ratio limits.
// (ratio, GenerateContent enum, 1K, 2K). Empty cells are not representable.
type Geometry = (&'static str, &'static str, &'static str, &'static str);
const SQUARE: Geometry = ("1:1", "ASPECT_RATIO_ONE_BY_ONE", "1024x1024", "2048x2048");
const BANANA_3: &[Geometry] = &[
    SQUARE,
    ("2:3", "ASPECT_RATIO_TWO_BY_THREE", "832x1248", "1664x2496"),
    ("3:2", "ASPECT_RATIO_THREE_BY_TWO", "1248x832", "2496x1664"),
    ("3:4", "ASPECT_RATIO_THREE_BY_FOUR", "864x1152", ""),
    ("4:3", "ASPECT_RATIO_FOUR_BY_THREE", "1152x864", ""),
];
const BANANA_2: &[Geometry] = &[
    SQUARE,
    ("2:3", "ASPECT_RATIO_TWO_BY_THREE", "848x1264", "1696x2528"),
    ("3:2", "ASPECT_RATIO_THREE_BY_TWO", "1264x848", "2528x1696"),
    ("3:4", "ASPECT_RATIO_THREE_BY_FOUR", "896x1200", "1792x2400"),
    ("4:3", "ASPECT_RATIO_FOUR_BY_THREE", "1200x896", "2400x1792"),
    ("4:5", "ASPECT_RATIO_FOUR_BY_FIVE", "928x1152", "1856x2304"),
    ("5:4", "ASPECT_RATIO_FIVE_BY_FOUR", "1152x928", "2304x1856"),
    (
        "9:16",
        "ASPECT_RATIO_NINE_BY_SIXTEEN",
        "768x1376",
        "1536x2752",
    ),
    (
        "16:9",
        "ASPECT_RATIO_SIXTEEN_BY_NINE",
        "1376x768",
        "2752x1536",
    ),
    (
        "21:9",
        "ASPECT_RATIO_TWENTY_ONE_BY_NINE",
        "1584x672",
        "3168x1344",
    ),
];

fn sizes(model: &str) -> &'static [Geometry] {
    match model.rsplit('/').next().unwrap_or_default() {
        "gemini-nano-banana-3" => BANANA_3,
        "gemini-nano-banana-2.1" | "gemini-3.1-flash-image" | "gemini-3-pro-image-preview" => {
            BANANA_2
        }
        _ => &[],
    }
}

pub(super) fn supports_size(model: &str, size: &str) -> bool {
    sizes(model)
        .iter()
        .any(|&(_, _, one, two)| size == one || size == two)
}

pub(super) fn dimensions(v: &Value, config: &Value, modern: bool, target: &str) -> Result<Value> {
    // Without a source model only square dimensions agree across families.
    let table = match sizes(v["model"].as_str().unwrap_or_default()) {
        [] => &[SQUARE][..],
        table => table,
    };
    let ratio = &config["aspectRatio"];
    let size = &config["imageSize"];
    let custom = target.starts_with("gpt-image-2.6-")
        || target.starts_with("gpt-image-2.5-")
        || matches!(target, "gpt-image-2" | "gpt-image-2-2026-04-21");
    for &(legacy, name, one, two) in table {
        if ratio == if modern { name } else { legacy } {
            if size == if modern { "IMAGE_SIZE_ONE_K" } else { "1K" } && (custom || legacy == "1:1")
            {
                return Ok(json!(one));
            }
            if custom && !two.is_empty() && size == if modern { "IMAGE_SIZE_TWO_K" } else { "2K" } {
                return Ok(json!(two));
            }
        }
    }
    Err(unsupported(
        "no exact image dimensions for this source and target",
    ))
}

pub(super) fn check_defaults(v: &Value, edit: bool) -> Result<()> {
    for (field, expected) in [
        ("stream", json!(false)),
        ("partial_images", json!(0)),
        ("quality", json!("auto")),
        ("moderation", json!("auto")),
        ("store", json!(false)),
    ] {
        if v.get(field).is_some_and(|x| !x.is_null() && *x != expected) {
            return Err(unsupported(&format!(
                "non-default {field} needs native image generation"
            )));
        }
    }
    if edit && v.get("n").is_some_and(|n| !n.is_null() && n != 1) {
        return Err(unsupported("image conversion supports one edit result"));
    }
    Ok(())
}

pub(super) fn to_google(v: &Value, model: &str, edit: bool) -> Result<Value> {
    let model = model.rsplit('/').next().unwrap_or_default();
    let geometry = match &v["size"] {
        Value::Null => None,
        s if s == "auto" => None,
        s => Some(
            sizes(model)
                .iter()
                .find_map(|&(ratio, name, one, two)| {
                    if s == one {
                        Some((ratio, name, "1K", "IMAGE_SIZE_ONE_K"))
                    } else if !two.is_empty() && s == two {
                        Some((ratio, name, "2K", "IMAGE_SIZE_TWO_K"))
                    } else {
                        None
                    }
                })
                .ok_or_else(|| unsupported("image size has no exact mapping for this model"))?,
        ),
    };
    let background = match &v["background"] {
        Value::Null => None,
        b if b == "auto" => None,
        b if model == "gemini-nano-banana-3" && b == "transparent" => Some("TRANSPARENT"),
        b if model == "gemini-nano-banana-3" && b == "opaque" => Some("OPAQUE"),
        _ => {
            return Err(unsupported(
                "explicit background requires gemini-nano-banana-3",
            ));
        }
    };
    let mime = match &v["output_format"] {
        Value::Null => None,
        f if f == "png" => Some("IMAGE_PNG"),
        f if f == "jpeg" => Some("IMAGE_JPEG"),
        _ => return Err(unsupported("unsupported Google output MIME type")),
    };
    if background == Some("TRANSPARENT") && mime == Some("IMAGE_JPEG") {
        return Err(Error::Invalid("transparent JPEG is invalid".into()));
    }
    if let Some(mime) = mime {
        if background.is_none() {
            let mut image = json!({"mimeType":mime,"delivery":"INLINE"});
            if let Some((_, name, _, size)) = geometry {
                image["aspectRatio"] = json!(name);
                image["imageSize"] = json!(size);
            }
            return Ok(json!({"responseFormat":{"image":image}}));
        }
        // The legacy background option already selects PNG for transparency
        // and JPEG for opaque output. Avoid mixing both config families.
        if background == Some("OPAQUE") && mime != "IMAGE_JPEG" {
            return Err(unsupported("opaque PNG requires a native format setting"));
        }
    }
    let mut config = if edit {
        json!({"responseModalities":["IMAGE"]})
    } else {
        json!({"responseModalities":["TEXT","IMAGE"]})
    };
    if let Some((ratio, _, size, _)) = geometry {
        config["imageConfig"] = json!({"aspectRatio":ratio,"imageSize":size});
    }
    if let Some(background) = background {
        config["imageConfig"]["background"] = json!(background);
    }
    Ok(config)
}

pub(super) fn from_google(v: &Value, model: &str, target: Format, edit: bool) -> Result<Value> {
    let g = &v["generationConfig"];
    fields(g, &["responseModalities", "imageConfig", "responseFormat"])?;
    let mut options = json!({});
    if let Some(format) = g.get("responseFormat") {
        if g.get("responseModalities").is_some() || g.get("imageConfig").is_some() {
            return Err(Error::Invalid(
                "conflicting Gemini image output controls".into(),
            ));
        }
        fields(format, &["image"])?;
        let image = &format["image"];
        fields(image, &["aspectRatio", "imageSize", "mimeType", "delivery"])?;
        if image
            .get("delivery")
            .is_some_and(|d| d != "INLINE" && d != "DELIVERY_UNSPECIFIED")
        {
            return Err(unsupported("image URI delivery requires native Gemini"));
        }
        if let Some(kind) = image.get("mimeType") {
            options["output_format"] = match kind.as_str() {
                Some("IMAGE_PNG") => json!("png"),
                Some("IMAGE_JPEG") => json!("jpeg"),
                _ => return Err(unsupported("unmapped Google output MIME type")),
            };
        }
        if image.get("aspectRatio").is_some() || image.get("imageSize").is_some() {
            options["size"] = dimensions(v, image, true, model)?;
        }
    } else {
        let modalities = g["responseModalities"]
            .as_array()
            .ok_or_else(|| unsupported("explicit image output required"))?;
        if !modalities.iter().any(|m| m == "IMAGE")
            || modalities
                .iter()
                .any(|m| m != "IMAGE" && (edit || m != "TEXT"))
        {
            return Err(unsupported("unsupported image modalities"));
        }
        if let Some(config) = g.get("imageConfig") {
            fields(config, &["aspectRatio", "imageSize", "background"])?;
            if config.get("aspectRatio").is_some() || config.get("imageSize").is_some() {
                options["size"] = dimensions(v, config, false, model)?;
            }
            match config["background"].as_str() {
                Some("TRANSPARENT" | "OPAQUE") => {
                    if config["background"] == "TRANSPARENT" && !model.starts_with("gpt-image-2.6-")
                    {
                        return Err(unsupported(
                            "target model lacks verified transparent output",
                        ));
                    }
                    options["background"] =
                        json!(config["background"].as_str().unwrap().to_ascii_lowercase());
                }
                Some("AUTO") => {}
                None if config["background"].is_null() => {}
                _ => return Err(unsupported("unknown image background")),
            }
        }
    }
    if !options.as_object().unwrap().is_empty()
        && (target != Format::Openai || !model.starts_with("gpt-image-"))
    {
        return Err(unsupported("image options require a GPT Image target"));
    }
    Ok(options)
}
