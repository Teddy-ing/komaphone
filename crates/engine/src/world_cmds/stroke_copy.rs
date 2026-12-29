use super::{CommandSpec, Deserialize, Edit, RegionKey, StrokeId, active, check_layer_writable, edit, error, fresh, identity, json, opened, parse, spec};
use photocraft_scene::shared::{StrokeCopyTarget, media::Credit};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Copy {
    stroke: StrokeId,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Paste {
    id: Option<StrokeId>,
    anchor: RegionKey,
    offset: [f64; 2],
    scale: f64,
    #[serde(default)]
    layer: Option<u8>,
    #[serde(default)]
    preserve_alpha: Option<bool>,
}

pub(super) fn specs() -> Vec<CommandSpec> {
    vec![
        spec("komaphone.world.stroke.copy", "Copy a synced stroke", r#"{"stroke":stroke_id}"#, opened, |s, p| {
            let p: Copy = parse(p)?;
            let active = active(s)?;
            let source =
                active.canonical.strokes.get(&p.stroke).filter(|source| source.visible).ok_or_else(|| error("Choose a visible, synchronized stroke"))?;
            let credit = if let Some(provenance) = &source.provenance {
                provenance.author.clone()
            } else if let Some(credit) = active.canonical.imported_credit(source.stroke.owner) {
                credit
            } else if s.worlds.is_local() && s.worlds.local_account.as_ref().is_some_and(|a| a.profile == source.stroke.owner) {
                Credit { profile: source.stroke.owner, label: "Local".into() }
            } else {
                let person = s
                    .worlds
                    .people
                    .iter()
                    .find(|person| person.profile == source.stroke.owner)
                    .ok_or_else(|| error("Refresh people before copying this artist's stroke"))?;
                Credit { profile: person.profile, label: person.display_name.clone() }
            };
            s.worlds.stroke_copy_source = Some((std::sync::Arc::clone(&active.canonical), p.stroke, credit));
            Ok(json!({"copied":true,"stroke":p.stroke}))
        }),
        spec(
            "komaphone.world.stroke.paste",
            "Paste an independent stroke into this canvas",
            r#"{"id":new_stroke_id?,"anchor":region,"offset":[x,y],"scale":number,"layer":integer?,"preserve_alpha":bool?}"#,
            opened,
            |s, p| {
                let p: Paste = parse(p)?;
                let layer = p.layer.unwrap_or(active(s)?.viewer.active_layer);
                check_layer_writable(s, layer)?;
                let lock_alpha = active(s)?.display.layers.get(usize::from(layer)).is_some_and(|meta| meta.lock_alpha);
                let (world, source, credit) = s.worlds.stroke_copy_source.as_ref().ok_or_else(|| error("Copy a synchronized stroke first"))?;
                let target = StrokeCopyTarget {
                    canvas: active(s)?.info.canvas,
                    id: p.id.map_or_else(|| StrokeId::new(&fresh()?).map_err(error), Ok)?,
                    owner: identity(s)?.0,
                    anchor: p.anchor,
                    offset: p.offset,
                    scale: p.scale,
                };
                let mut action = world.copy_stroke(*source, credit.clone(), target).map_err(error)?;
                if let Edit::CopyStroke { stroke, .. } = &mut action {
                    stroke.layer = layer;
                    if lock_alpha {
                        if stroke.erase {
                            return Err(error("Transparent pixels are locked on this layer — unlock Alpha Lock to paste an erase stroke"));
                        }
                        if p.preserve_alpha == Some(false) {
                            return Err(error("Transparent pixels are locked on this layer"));
                        }
                        stroke.preserve_alpha = true;
                    } else if let Some(preserve_alpha) = p.preserve_alpha {
                        if preserve_alpha && stroke.erase {
                            return Err(error("Eraser strokes cannot preserve transparent pixels"));
                        }
                        stroke.preserve_alpha = preserve_alpha;
                    }
                    stroke.validate().map_err(error)?;
                }
                edit(s, action)
            },
        ),
    ]
}
