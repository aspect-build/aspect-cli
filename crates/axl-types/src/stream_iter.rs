use allocative::Allocative;

use derive_more::Display;
use starlark::starlark_simple_value;
use std::fmt::Debug;
use std::io::Read;

use starlark::typing::Ty;
use starlark::values;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::ProvidesStaticType;
use starlark::values::Trace;
use starlark::values::starlark_value;

use crate::stream;

#[derive(Debug, ProvidesStaticType, Display, Trace, NoSerialize, Allocative)]
#[display("<ReadIterator>")]
pub struct ReadIterator {
    #[allocative(skip)]
    readable: stream::Readable,
}

impl ReadIterator {
    pub fn new(readable: stream::Readable) -> Self {
        Self { readable }
    }
}

#[starlark_value(type = "ReadIterator")]
impl<'v> values::StarlarkValue<'v> for ReadIterator {
    fn get_type_starlark_repr() -> Ty {
        Ty::iter(Ty::string())
    }

    unsafe fn iter_next(&self, _index: usize, heap: Heap<'v>) -> Option<values::Value<'v>> {
        let mut buf = vec![0; 65536];
        let r = match &self.readable {
            stream::Readable::Stdin(stdin) => (&**stdin).read(&mut buf),
            stream::Readable::ChildStderr(err) => err.lock().unwrap().borrow_mut().read(&mut buf),
            stream::Readable::ChildStdout(out) => out.lock().unwrap().borrow_mut().read(&mut buf),
            stream::Readable::Pipe(pipe) => pipe.lock().unwrap().borrow_mut().read(&mut buf),
            stream::Readable::File(file) => file.lock().unwrap().read(&mut buf),
        };
        if r.is_err() {
            return None;
        }
        let size = r.unwrap();
        if size == 0 {
            return None;
        }
        Some(heap.alloc(starlark::values::bytes::StarlarkBytes::new(&buf[0..size])))
    }
    unsafe fn iter_stop(&self) {}
}

starlark_simple_value!(ReadIterator);
