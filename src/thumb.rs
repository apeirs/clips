//! `Thumb`: a container that is always 16:9 of the width it gets, so grid cards line up
//! whether or not their thumbnail has loaded yet.

use gtk::{glib, prelude::*, subclass::prelude::*};

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Thumb;

    #[glib::object_subclass]
    impl ObjectSubclass for Thumb {
        const NAME: &'static str = "ClipsThumb";
        type Type = super::Thumb;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for Thumb {
        fn dispose(&self) {
            while let Some(child) = self.obj().first_child() {
                child.unparent();
            }
        }
    }

    impl WidgetImpl for Thumb {
        fn request_mode(&self) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::HeightForWidth
        }

        fn measure(&self, orientation: gtk::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            match orientation {
                gtk::Orientation::Horizontal => (160, 320, -1, -1),
                _ => {
                    let w = if for_size > 0 { for_size } else { 320 };
                    let h = w * 9 / 16;
                    (h, h, -1, -1)
                }
            }
        }

        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            if let Some(child) = self.obj().first_child() {
                child.allocate(width, height, baseline, None);
            }
        }
    }
}

glib::wrapper! {
    pub struct Thumb(ObjectSubclass<imp::Thumb>) @extends gtk::Widget, @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Thumb {
    pub fn new(child: &impl IsA<gtk::Widget>) -> Self {
        let t: Self = glib::Object::new();
        child.set_parent(&t);
        t.set_overflow(gtk::Overflow::Hidden);
        t.add_css_class("thumb");
        t
    }
}
