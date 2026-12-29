//! The limit on what a frontmatter block's aliases reach (work/
//! roadmap-122-webhooks FEATURE_SPEC § 5.2): `serde_yaml` bounds how
//! often an alias is followed and how deep a block nests, not how many
//! values that reads, so a flat 15 KB block expands to millions. The
//! server holds a block to the same three limits.

use std::collections::HashMap;
use std::mem::MaybeUninit;

use unsafe_libyaml as unsafe_yaml;

/// Values reached through aliases, counted each time an alias is followed.
const MAX_ALIASED_VALUES: usize = 100_000;

/// One event of a block, as `serde_yaml` holds them.
enum Event {
    Scalar,
    /// The slot of the anchor it names.
    Alias(usize),
    Start,
    End,
}

/// Whether the aliases of `block` reach more values than are read. A block
/// that does not parse is answered no: reading it refuses it.
pub fn aliases_reach_too_much(block: &str) -> bool {
    if !block.contains('*') {
        return false;
    }
    let Some((events, slots)) = events_of(block) else {
        return false;
    };
    // Each open walk: where it stands and how many collections it is in.
    // The first is the block's own, whose values no alias reached.
    let mut walks = vec![(0, 0)];
    let mut reached = 0;
    while let Some(walk) = walks.last_mut() {
        let Some(event) = events.get(walk.0) else {
            break;
        };
        walk.0 += 1;
        let mut followed = None;
        match event {
            Event::Start => walk.1 += 1,
            Event::End => walk.1 -= 1,
            Event::Scalar => {}
            Event::Alias(slot) => followed = slots.get(slot).copied(),
        }
        let is_over = walk.1 == 0;
        if walks.len() > 1 && matches!(event, Event::Scalar | Event::Start) {
            reached += 1;
            if reached > MAX_ALIASED_VALUES {
                return true;
            }
        }
        if is_over && walks.len() > 1 {
            walks.pop();
        }
        if let Some(at) = followed {
            walks.push((at, 0));
        }
    }
    false
}

/// The events of the block's first document and where each anchor's node
/// starts, by its slot. A name takes the count of names so far as its slot,
/// as `serde_yaml` numbers them, so one given twice hands its new slot to
/// the next name too.
fn events_of(block: &str) -> Option<(Vec<Event>, HashMap<usize, usize>)> {
    let mut events = Vec::new();
    let mut names: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut slots = HashMap::new();
    let mut parser = Parser::new(block);
    loop {
        let (kind, anchor) = parser.next()?;
        let event = match kind {
            unsafe_yaml::YAML_STREAM_END_EVENT | unsafe_yaml::YAML_DOCUMENT_END_EVENT => {
                return Some((events, slots));
            }
            unsafe_yaml::YAML_ALIAS_EVENT => Event::Alias(*names.get(anchor.as_ref()?)?),
            unsafe_yaml::YAML_SCALAR_EVENT => Event::Scalar,
            unsafe_yaml::YAML_SEQUENCE_START_EVENT | unsafe_yaml::YAML_MAPPING_START_EVENT => {
                Event::Start
            }
            unsafe_yaml::YAML_SEQUENCE_END_EVENT | unsafe_yaml::YAML_MAPPING_END_EVENT => {
                Event::End
            }
            _ => continue,
        };
        if let (Event::Scalar | Event::Start, Some(name)) = (&event, anchor) {
            let slot = names.len();
            names.insert(name, slot);
            slots.insert(slot, events.len());
        }
        events.push(event);
    }
}

/// The parser under `serde_yaml`, which answers no events of its own.
struct Parser<'a> {
    raw: Box<MaybeUninit<unsafe_yaml::yaml_parser_t>>,
    _block: std::marker::PhantomData<&'a str>,
}

impl<'a> Parser<'a> {
    fn new(block: &'a str) -> Parser<'a> {
        let mut raw = Box::new(MaybeUninit::uninit());
        // SAFETY: the parser is initialised before any other call, keeps its
        // address (it is boxed), and reads `block`, which `'a` outlives.
        unsafe {
            let parser = raw.as_mut_ptr();
            assert!(
                unsafe_yaml::yaml_parser_initialize(parser).ok,
                "no memory for a parser"
            );
            unsafe_yaml::yaml_parser_set_encoding(parser, unsafe_yaml::YAML_UTF8_ENCODING);
            unsafe_yaml::yaml_parser_set_input_string(parser, block.as_ptr(), block.len() as u64);
        }
        Parser {
            raw,
            _block: std::marker::PhantomData,
        }
    }

    /// The next event's kind and the anchor it carries, none where the
    /// block does not parse.
    #[allow(clippy::should_implement_trait)]
    fn next(&mut self) -> Option<(unsafe_yaml::yaml_event_type_t, Option<Vec<u8>>)> {
        let mut event = MaybeUninit::<unsafe_yaml::yaml_event_t>::uninit();
        // SAFETY: the parser is initialised; the event is read only once the
        // call filled it, through the member its kind names, and freed once.
        unsafe {
            let event = event.as_mut_ptr();
            if unsafe_yaml::yaml_parser_parse(self.raw.as_mut_ptr(), event).fail {
                return None;
            }
            let kind = (*event).type_;
            let anchor = match kind {
                unsafe_yaml::YAML_ALIAS_EVENT => (*event).data.alias.anchor,
                unsafe_yaml::YAML_SCALAR_EVENT => (*event).data.scalar.anchor,
                unsafe_yaml::YAML_SEQUENCE_START_EVENT => (*event).data.sequence_start.anchor,
                unsafe_yaml::YAML_MAPPING_START_EVENT => (*event).data.mapping_start.anchor,
                _ => std::ptr::null_mut(),
            };
            let anchor = (!anchor.is_null())
                .then(|| std::ffi::CStr::from_ptr(anchor.cast()).to_bytes().to_vec());
            unsafe_yaml::yaml_event_delete(event);
            Some((kind, anchor))
        }
    }
}

impl Drop for Parser<'_> {
    fn drop(&mut self) {
        // SAFETY: initialised in `new`, and deleted here alone.
        unsafe { unsafe_yaml::yaml_parser_delete(self.raw.as_mut_ptr()) }
    }
}
