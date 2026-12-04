# js_visibility refuses a label Gazelle cannot parse

`//a:b,//c:d` is one label to aspect-gazelle, which splits `js_visibility`
on spaces only, and its name holds a `:`, which Gazelle's `label.Parse`
refuses: the run fails and writes nothing.
