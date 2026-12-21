//! Typing into text fields: keys go to blitz's text editor (caret, selection,
//! clipboard shortcuts), and the `input` / `change` events it raises come back
//! so the app can run its listeners (search, inspector fields).

use std::cell::RefCell;
use std::rc::Rc;
use std::str::FromStr;

use blitz_dom::{BaseDocument, Document};
use blitz_traits::SmolStr;
use blitz_traits::events::{
    BlitzKeyEvent, DomEvent, DomEventData, EventState, KeyState, UiEvent, UiEventData,
};
use blitz_traits::node_id::NodeId;
use keyboard_types::{Code, Key, Location, Modifiers};

use crate::KeyEvent;

/// What a key did to a text field.
#[derive(Default, Debug)]
pub struct Edits {
    /// Fields whose value changed (`input` events), in order.
    pub input: Vec<NodeId>,
    /// Fields that committed a change (`change` events).
    pub change: Vec<NodeId>,
}

struct Recorder(Rc<RefCell<Edits>>);

impl blitz_dom::EventHandler for Recorder {
    fn handle_event(
        &mut self,
        _chain: &[NodeId],
        event: &mut DomEvent,
        _doc: &mut dyn Document,
        _state: &mut EventState,
    ) {
        match event.data {
            DomEventData::Input(_) => self.0.borrow_mut().input.push(event.target),
            DomEventData::Change(_) => self.0.borrow_mut().change.push(event.target),
            _ => {}
        }
    }
}

/// Whether `id` is an editable text control (`<input>` text-like or `<textarea>`).
pub fn is_text_field(doc: &BaseDocument, id: NodeId) -> bool {
    doc.get_node(id)
        .and_then(|n| n.element_data())
        .is_some_and(|e| e.text_input_data().is_some())
}

fn blitz_key(e: &KeyEvent, state: KeyState) -> BlitzKeyEvent {
    let mut modifiers = Modifiers::empty();
    if e.ctrl {
        modifiers |= Modifiers::CONTROL;
    }
    if e.shift {
        modifiers |= Modifiers::SHIFT;
    }
    if e.alt {
        modifiers |= Modifiers::ALT;
    }
    let key = Key::from_str(&e.key).unwrap_or(Key::Character(e.key.clone()));
    let text = match &key {
        Key::Character(c) if !e.ctrl => Some(SmolStr::from(c.as_str())),
        _ => None,
    };
    BlitzKeyEvent {
        key,
        code: Code::from_str(&e.code).unwrap_or(Code::Unidentified),
        modifiers,
        location: Location::Standard,
        is_auto_repeating: e.repeat,
        is_composing: false,
        state,
        text,
    }
}

/// Send a key to the focused text field of `doc`.
pub fn key(doc: &mut BaseDocument, e: &KeyEvent, down: bool) -> Edits {
    let state = if down {
        KeyState::Pressed
    } else {
        KeyState::Released
    };
    let event = blitz_key(e, state);
    send(
        doc,
        if down {
            UiEventData::KeyDown(event)
        } else {
            UiEventData::KeyUp(event)
        },
    )
}

/// Paste `text` into the focused text field of `doc`.
pub fn paste(doc: &mut BaseDocument, text: String) -> Edits {
    send(doc, UiEventData::Paste(text.into()))
}

fn send(doc: &mut BaseDocument, data: UiEventData) -> Edits {
    let timestamp = doc.frame_time();
    let edits = Rc::new(RefCell::new(Edits::default()));
    blitz_dom::EventDriver::new(doc, Recorder(edits.clone()))
        .handle_ui_event(UiEvent::new(data, timestamp));
    edits.take()
}
