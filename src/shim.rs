//! Form controls the way Chromium draws them, as light DOM the stylesheet can
//! reach: `<select>` gets a value box and the menulist arrow, a range input gets
//! its track and thumb, an empty input with a placeholder shows the placeholder.
//! The mockup CSS addresses the browser's internal parts through pseudo-elements;
//! `shim_css` rewrites those selectors to the light DOM children.

use blitz_dom::{Attribute, BaseDocument, LocalName, Namespace, NodeId, QualName, ns};

/// Rules for the light DOM parts. Author origin, placed before the mockup CSS,
/// so the mockup still wins wherever it styles the same element.
pub const SHIM_CSS: &str = r#"
select{display:inline-grid;grid-template-columns:minmax(0,1fr) auto;align-items:center;white-space:nowrap;position:relative;text-align:start}
select>option,select>cy-value{grid-area:1/1;display:block;padding-inline-start:4px;overflow:hidden;text-overflow:ellipsis;white-space:pre}
select>option{visibility:hidden;height:0}
select>cy-gap{grid-area:1/2;display:block;width:var(--cy-arrow-gap,16px)}
select>cy-arrow{position:absolute;display:block;top:50%;right:var(--cy-arrow-right,3px);width:.7em;height:.45em;translate:0 -50%}
select>cy-arrow>svg{display:block!important;width:100%!important;height:100%!important;fill:none!important;stroke:currentColor!important;stroke-width:2.6!important;stroke-linecap:butt!important;stroke-linejoin:miter!important;filter:none!important}
dialog[data-cy-modal]{position:fixed;overflow:auto;visibility:visible;inset-block-start:0;inset-block-end:0;height:fit-content;max-width:calc(100% - 6px - 2em);max-height:calc(100% - 6px - 2em);z-index:2147483642}
cy-backdrop{display:none}
[inert],[inert] *{pointer-events:none!important;user-select:none!important}
dialog[data-cy-modal][open]+cy-backdrop{display:block;position:fixed;inset:0;z-index:2147483641;background:rgba(0,0,0,.1)}
input[type=checkbox]{box-sizing:border-box;width:13px!important;height:13px!important;padding:0!important;border:0!important;background:none!important;box-shadow:none!important;margin:3px 3px 3px 4px}
input[type=range]{border:initial;padding:initial;background-color:initial}
input[type=range]>cy-container{display:flex;align-items:center;height:100%;width:100%}
input[type=range]>cy-container>cy-track{display:block;flex:1 1 auto;position:relative}
input[type=range]>cy-container>cy-track>cy-thumb{display:block;position:absolute;top:0;left:calc(var(--cy-frac,0)*100%);translate:calc(var(--cy-frac,0)*-100%) 0}
"#;

/// Rewrite browser-internal pseudo-elements to the light DOM parts.
pub fn shim_css(css: &str) -> String {
    css.replace("::-webkit-slider-runnable-track", ">cy-container>cy-track")
        .replace("::-webkit-slider-thumb", ">cy-container>cy-track>cy-thumb")
        .replace("::placeholder", "[data-cy-placeholder]")
        // The top layer: a modal dialog's backdrop is the element after it.
        .replace("::backdrop", "[data-cy-modal][open]+cy-backdrop")
}

fn html(name: &str) -> QualName {
    QualName::new(None, ns!(html), LocalName::from(name))
}

fn svg(name: &str) -> QualName {
    QualName::new(
        None,
        Namespace::from("http://www.w3.org/2000/svg"),
        LocalName::from(name),
    )
}

fn attr(name: &str, value: &str) -> Attribute {
    Attribute {
        name: QualName::new(None, ns!(), LocalName::from(name)),
        value: value.to_string(),
    }
}

fn text_of(doc: &BaseDocument, id: NodeId) -> String {
    doc.get_node(id)
        .map(|n| n.text_content())
        .unwrap_or_default()
}

/// Add the light DOM parts under `root` (the whole document after a parse,
/// or the subtree that received new markup).
pub fn apply(doc: &mut BaseDocument, root: NodeId) {
    let selects = doc
        .query_selector_all_in(root, "select")
        .unwrap_or_default();
    let ranges = doc
        .query_selector_all_in(root, "input[type=range]")
        .unwrap_or_default();
    let fields = doc
        .query_selector_all_in(root, "input[placeholder]")
        .unwrap_or_default();

    let selects: Vec<(NodeId, String)> = selects
        .into_iter()
        .filter(|&id| {
            doc.query_selector_all_in(id, "cy-value")
                .map(|v| v.is_empty())
                .unwrap_or(true)
        })
        .map(|id| {
            if let Some(node) = doc.get_node(id)
                && node.attr(LocalName::from("data-multi")).is_some()
                && let Some(summary) = node.attr(LocalName::from("aria-description"))
            {
                return (id, summary.to_owned());
            }
            let options = doc.query_selector_all_in(id, "option").unwrap_or_default();
            let chosen = options
                .iter()
                .copied()
                .find(|&o| {
                    doc.get_node(o)
                        .and_then(|n| n.attr(blitz_dom::local_name!("selected")))
                        .is_some()
                })
                .or_else(|| options.first().copied());
            (id, chosen.map(|o| text_of(doc, o)).unwrap_or_default())
        })
        .collect();
    let ranges: Vec<(NodeId, f64)> = ranges
        .into_iter()
        .filter(|&id| {
            doc.query_selector_all_in(id, "cy-container")
                .map(|v| v.is_empty())
                .unwrap_or(true)
        })
        .map(|id| {
            let node = doc.get_node(id).unwrap();
            let num = |name: &str, fallback: f64| {
                node.attr(LocalName::from(name))
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .unwrap_or(fallback)
            };
            let (min, max) = (num("min", 0.0), num("max", 100.0));
            let value = num("value", (min + max) / 2.0).clamp(min.min(max), max.max(min));
            let frac = if max > min {
                (value - min) / (max - min)
            } else {
                0.0
            };
            (id, frac)
        })
        .collect();
    let fields: Vec<(NodeId, String)> = fields
        .into_iter()
        .filter_map(|id| {
            let node = doc.get_node(id)?;
            let empty = node
                .attr(blitz_dom::local_name!("value"))
                .is_none_or(str::is_empty);
            let placeholder = node
                .attr(blitz_dom::local_name!("placeholder"))?
                .to_string();
            (empty && !placeholder.is_empty()).then_some((id, placeholder))
        })
        .collect();

    let mut m = doc.mutate();
    for (id, value) in selects {
        let value_text = m.create_text_node(&value);
        let value_box = m.create_element(html("cy-value"), vec![]);
        m.append_children(value_box, &[value_text]);
        let gap = m.create_element(html("cy-gap"), vec![]);
        let path = m.create_element(svg("path"), vec![attr("d", "M1 1 5 5 9 1")]);
        let icon = m.create_element(
            svg("svg"),
            vec![attr("viewBox", "0 0 10 6"), attr("aria-hidden", "true")],
        );
        m.append_children(icon, &[path]);
        let arrow = m.create_element(html("cy-arrow"), vec![]);
        m.append_children(arrow, &[icon]);
        m.prepend_nodes(id, &[value_box, gap, arrow]);
    }
    for (id, frac) in ranges {
        let thumb = m.create_element(html("cy-thumb"), vec![]);
        let track = m.create_element(html("cy-track"), vec![]);
        m.append_children(track, &[thumb]);
        let container = m.create_element(html("cy-container"), vec![]);
        m.append_children(container, &[track]);
        m.append_children(id, &[container]);
        m.set_style_property(id, "--cy-frac", &format!("{frac}"));
    }
    for (id, placeholder) in fields {
        m.set_attribute(
            id,
            QualName::new(None, ns!(), LocalName::from("value")),
            &placeholder,
        );
        m.set_attribute(
            id,
            QualName::new(None, ns!(), LocalName::from("data-cy-placeholder")),
            "",
        );
    }
}
