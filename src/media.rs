//! A GtkMediaStream on GStreamer for the player page. GTK on Linux brings its own; GTK for Windows
//! has none, so there gtk::Video plays through this. `CLIPS_GST_PLAYER=1` uses it on Linux too.

use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;
use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene, prelude::*};
use std::cell::{Cell, RefCell};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct GstStream {
        pub pipeline: RefCell<Option<gst::Pipeline>>,
        pub volume: RefCell<Option<gst::Element>>,
        pub has_audio: Arc<AtomicBool>,
        pub has_video: Arc<AtomicBool>,
        pub texture: RefCell<Option<gdk::Texture>>,
        pub size: Cell<(i32, i32)>,
        pub ticker: RefCell<Option<glib::SourceId>>,
        pub bus_watch: RefCell<Option<gst::bus::BusWatchGuard>>,
        /// A seek is under way; GTK hears when it is done.
        pub seeking: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for GstStream {
        const NAME: &'static str = "ClipsGstStream";
        type Type = super::GstStream;
        type ParentType = gtk::MediaStream;
        type Interfaces = (gdk::Paintable,);
    }

    impl ObjectImpl for GstStream {
        fn dispose(&self) {
            if let Some(t) = self.ticker.take() {
                t.remove();
            }
            self.bus_watch.take();
            if let Some(p) = self.pipeline.take() {
                let _ = p.set_state(gst::State::Null);
            }
        }
    }

    impl MediaStreamImpl for GstStream {
        fn play(&self) -> bool {
            let Some(p) = self.pipeline.borrow().clone() else { return false };
            if self.obj().is_ended() {
                let _ = p.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT, gst::ClockTime::ZERO);
            }
            p.set_state(gst::State::Playing).is_ok()
        }

        fn pause(&self) {
            if let Some(p) = self.pipeline.borrow().as_ref() {
                let _ = p.set_state(gst::State::Paused);
            }
        }

        fn seek(&self, timestamp: i64) {
            let Some(p) = self.pipeline.borrow().clone() else { return };
            self.seeking.set(true);
            let at = gst::ClockTime::from_useconds(timestamp.max(0) as u64);
            if p.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE, at).is_err() {
                self.seeking.set(false);
                self.obj().seek_failed();
            }
        }

        fn update_audio(&self, muted: bool, volume: f64) {
            if let Some(v) = self.volume.borrow().as_ref() {
                v.set_property("mute", muted);
                v.set_property("volume", volume.powi(3));
            }
        }
    }

    impl PaintableImpl for GstStream {
        fn snapshot(&self, snapshot: &gdk::Snapshot, width: f64, height: f64) {
            if let (Some(t), Some(s)) = (self.texture.borrow().as_ref(), snapshot.downcast_ref::<gtk::Snapshot>()) {
                s.append_texture(t, &graphene::Rect::new(0.0, 0.0, width as f32, height as f32));
            }
        }

        fn current_image(&self) -> gdk::Paintable {
            match self.texture.borrow().as_ref() {
                Some(t) => t.clone().upcast(),
                None => gdk::Paintable::new_empty(self.size.get().0, self.size.get().1),
            }
        }

        fn intrinsic_width(&self) -> i32 {
            self.size.get().0
        }

        fn intrinsic_height(&self) -> i32 {
            self.size.get().1
        }

        fn intrinsic_aspect_ratio(&self) -> f64 {
            let (w, h) = self.size.get();
            if h > 0 { w as f64 / h as f64 } else { 0.0 }
        }
    }
}

glib::wrapper! {
    pub struct GstStream(ObjectSubclass<imp::GstStream>) @extends gtk::MediaStream, @implements gdk::Paintable;
}

struct Frame {
    data: glib::Bytes,
    w: i32,
    h: i32,
    stride: usize,
}

/// Video frames as RGBA: converted on the GPU with Direct3D 11 when it's there.
fn video_sink(tx: async_channel::Sender<Frame>) -> Option<gst::Element> {
    let bin = gst::Bin::new();
    let sink = gst_app::AppSink::builder().caps(&gst::Caps::builder("video/x-raw").field("format", "RGBA").build()).max_buffers(1).drop(true).sync(true).build();
    let d3d11 = ["d3d11upload", "d3d11convert", "d3d11download"].iter().all(|f| gst::ElementFactory::find(f).is_some());
    // Only memory the converters can read (hardware decoders otherwise hand out CUDA and the like).
    let accept = gst::ElementFactory::make("capsfilter").build().ok()?;
    let caps = if d3d11 { "video/x-raw(memory:D3D11Memory); video/x-raw" } else { "video/x-raw" };
    accept.set_property("caps", caps.parse::<gst::Caps>().ok()?);
    let mut chain: Vec<gst::Element> = vec![accept];
    if d3d11 {
        chain.push(gst::ElementFactory::make("d3d11upload").build().ok()?);
        chain.push(gst::ElementFactory::make("d3d11convert").build().ok()?);
        let f = gst::ElementFactory::make("capsfilter").build().ok()?;
        f.set_property("caps", gst::Caps::builder("video/x-raw").features(["memory:D3D11Memory"]).field("format", "RGBA").build());
        chain.push(f);
        chain.push(gst::ElementFactory::make("d3d11download").build().ok()?);
    } else {
        chain.push(gst::ElementFactory::make("videoconvert").property("n-threads", 4u32).build().ok()?);
    }
    chain.push(sink.clone().upcast());
    let tx2 = tx.clone();
    bin.add_many(&chain).ok()?;
    gst::Element::link_many(&chain).ok()?;
    let pad = chain[0].static_pad("sink")?;
    bin.add_pad(&gst::GhostPad::with_target(&pad).ok()?).ok()?;
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |s| {
                let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                send(&tx, &sample);
                Ok(gst::FlowSuccess::Ok)
            })
            .new_preroll(move |s| {
                let sample = s.pull_preroll().map_err(|_| gst::FlowError::Eos)?;
                send(&tx2, &sample);
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    Some(bin.upcast())
}

fn send(tx: &async_channel::Sender<Frame>, sample: &gst::Sample) {
    let (Some(buf), Some(caps)) = (sample.buffer_owned(), sample.caps()) else { return };
    let Ok(info) = gstreamer_video::VideoInfo::from_caps(caps) else { return };
    // Direct3D pads rows; the buffer says by how much.
    let (offset, stride) = buf.meta::<gstreamer_video::VideoMeta>().map(|m| (m.offset()[0], m.stride()[0])).unwrap_or((info.offset()[0], info.stride()[0]));
    let Ok(map) = buf.into_mapped_buffer_readable() else { return };
    let bytes = glib::Bytes::from_owned(map);
    let data = if offset > 0 { glib::Bytes::from(&bytes[offset..]) } else { bytes };
    let frame = Frame { data, w: info.width() as i32, h: info.height() as i32, stride: stride as usize };
    let _ = tx.force_send(frame);
}

impl GstStream {
    pub fn new(path: &Path) -> GstStream {
        let obj: GstStream = glib::Object::new();
        let imp = obj.imp();
        let (tx, rx) = async_channel::bounded::<Frame>(1);
        let pipeline = gst::Pipeline::new();
        let parts = (|| {
            let dec = gst::ElementFactory::make("uridecodebin").property("uri", gtk::gio::File::for_path(path).uri().as_str()).build().ok()?;
            let video = video_sink(tx)?;
            let audio: Vec<gst::Element> = ["queue", "audioconvert", "audioresample", "volume", "autoaudiosink"].iter().map(|f| gst::ElementFactory::make(f).build().ok()).collect::<Option<_>>()?;
            pipeline.add_many([&dec, &video]).ok()?;
            pipeline.add_many(&audio).ok()?;
            gst::Element::link_many(&audio).ok()?;
            Some((dec, video, audio))
        })();
        let Some((dec, video, audio)) = parts else {
            obj.set_error(glib::Error::new(gtk::gio::IOErrorEnum::NotSupported, "GStreamer plugins are missing"));
            return obj;
        };
        imp.volume.replace(Some(audio[3].clone()));
        // The picture and the first audio track (like GTK's own player); other tracks go nowhere.
        let (vpad, apad) = (video.static_pad("sink").unwrap(), audio[0].static_pad("sink").unwrap());
        let (has_audio, has_video) = (imp.has_audio.clone(), imp.has_video.clone());
        let pipe = pipeline.downgrade();
        dec.connect_pad_added(move |_, pad| {
            let kind = pad.current_caps().or_else(|| Some(pad.query_caps(None))).and_then(|c| c.structure(0).map(|s| s.name().to_string())).unwrap_or_default();
            let target = if kind.starts_with("video/") && !vpad.is_linked() {
                has_video.store(true, Ordering::Relaxed);
                Some(vpad.clone())
            } else if kind.starts_with("audio/") && !apad.is_linked() {
                has_audio.store(true, Ordering::Relaxed);
                Some(apad.clone())
            } else {
                None
            };
            let target = target.or_else(|| {
                let p = pipe.upgrade()?;
                let sink = gst::ElementFactory::make("fakesink").property("sync", true).build().ok()?;
                p.add(&sink).ok()?;
                let _ = sink.sync_state_with_parent();
                sink.static_pad("sink")
            });
            if let Some(t) = target {
                let _ = pad.link(&t);
            }
        });
        // Frames to the main thread.
        let weak = obj.downgrade();
        glib::spawn_future_local(async move {
            while let Ok(f) = rx.recv().await {
                let Some(obj) = weak.upgrade() else { break };
                let imp = obj.imp();
                let tex = gdk::MemoryTexture::new(f.w, f.h, gdk::MemoryFormat::R8g8b8a8, &f.data, f.stride);
                let resized = imp.size.get() != (f.w, f.h);
                imp.size.set((f.w, f.h));
                imp.texture.replace(Some(tex.upcast()));
                if resized {
                    obj.invalidate_size();
                }
                obj.invalidate_contents();
            }
        });
        let weak = obj.downgrade();
        let watch = pipeline.bus().and_then(|bus| {
            bus.add_watch_local(move |_, msg| {
                let Some(obj) = weak.upgrade() else { return glib::ControlFlow::Break };
                obj.on_message(msg);
                glib::ControlFlow::Continue
            })
            .ok()
        });
        imp.bus_watch.replace(watch);
        let _ = pipeline.set_state(gst::State::Paused);
        imp.pipeline.replace(Some(pipeline));
        let weak = obj.downgrade();
        let tick = glib::timeout_add_local(std::time::Duration::from_millis(40), move || {
            let Some(obj) = weak.upgrade() else { return glib::ControlFlow::Break };
            if obj.is_playing() && !obj.imp().seeking.get() {
                if let Some(pos) = obj.imp().pipeline.borrow().as_ref().and_then(|p| p.query_position::<gst::ClockTime>()) {
                    obj.update(pos.useconds() as i64);
                }
            }
            glib::ControlFlow::Continue
        });
        imp.ticker.replace(Some(tick));
        obj
    }

    fn on_message(&self, msg: &gst::Message) {
        let imp = self.imp();
        let Some(p) = imp.pipeline.borrow().clone() else { return };
        match msg.view() {
            gst::MessageView::AsyncDone(_) => {
                if !self.is_prepared() {
                    let dur = p.query_duration::<gst::ClockTime>().map(|d| d.useconds() as i64).unwrap_or(0);
                    self.stream_prepared(imp.has_audio.load(Ordering::Relaxed), imp.has_video.load(Ordering::Relaxed), true, dur);
                }
                if imp.seeking.replace(false) {
                    self.seek_success();
                    if let Some(pos) = p.query_position::<gst::ClockTime>() {
                        self.update(pos.useconds() as i64);
                    }
                }
            }
            gst::MessageView::Eos(_) => {
                if self.is_loop() {
                    let _ = p.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT, gst::ClockTime::ZERO);
                } else {
                    if let Some(d) = p.query_duration::<gst::ClockTime>() {
                        self.update(d.useconds() as i64);
                    }
                    self.stream_ended();
                }
            }
            gst::MessageView::Error(e) => {
                eprintln!("player: {} ({})", e.error(), e.debug().unwrap_or_default());
                let _ = p.set_state(gst::State::Null);
                self.set_error(e.error());
            }
            _ => {}
        }
    }
}

/// Show `path` in the player (or nothing).
pub fn set_file(video: &gtk::Video, path: Option<&Path>) {
    let own = cfg!(windows) || std::env::var_os("CLIPS_GST_PLAYER").is_some();
    if !own {
        video.set_file(path.map(gtk::gio::File::for_path).as_ref());
        return;
    }
    if let Some(old) = video.media_stream() {
        old.pause();
    }
    match path {
        Some(p) => video.set_media_stream(Some(&GstStream::new(p))),
        None => video.set_media_stream(None::<&gtk::MediaStream>),
    }
}
