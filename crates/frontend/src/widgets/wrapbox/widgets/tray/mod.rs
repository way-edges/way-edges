mod draw;
mod item;
mod layout;
mod module;

use std::{
    cell::RefCell,
    ops::Deref,
    rc::{Rc, Weak},
};

use backend::tray::{init_tray_client, register_tray, TrayBackendHandle, TrayMsg};
use config::def::widgets::wrapbox::tray::TrayConfig;
use module::{new_tray_module, TrayModule};

use crate::{
    mouse_state::MouseEvent,
    widgets::wrapbox::{box_traits::BoxedWidget, BoxTemporaryCtx},
};

#[derive(Debug)]
pub struct TrayCtx {
    module: TrayModule,
    backend_handle: TrayBackendHandle,
}

impl TrayCtx {
    fn content(&mut self) -> cairo::ImageSurface {
        self.module.draw_content(self.backend_handle.get_tray_map())
    }

    fn on_mouse_event(&mut self, e: MouseEvent) -> bool {
        self.module.on_mouse_event(e)
    }
}

#[derive(Debug)]
pub struct TrayCtxRc(Rc<RefCell<TrayCtx>>);
impl BoxedWidget for TrayCtxRc {
    fn content(&mut self) -> cairo::ImageSurface {
        self.0.borrow_mut().content()
    }

    fn on_mouse_event(&mut self, e: MouseEvent) -> bool {
        self.0.borrow_mut().on_mouse_event(e)
    }
}

pub fn init_widget(box_temp_ctx: &mut BoxTemporaryCtx, config: TrayConfig) -> TrayCtxRc {
    init_tray_client();

    let rc = Rc::new_cyclic(|weak: &Weak<RefCell<TrayCtx>>| {
        let weak = weak.clone();

        let mut module = new_tray_module(config, box_temp_ctx.animation_list());

        let s = box_temp_ctx.make_redraw_channel(move |_, dest: TrayMsg| {
            let Some(module) = weak.upgrade() else {
                return;
            };

            let mut m = module.borrow_mut();

            use backend::tray::TrayEventSignal::*;
            match dest {
                Add(dest, tray) => {
                    let tray_map = m.backend_handle.get_tray_map_mut();
                    tray_map.add_tray(dest.clone(), tray.clone());
                    m.module.add_tray(dest, tray.lock().unwrap().deref(), true);
                }
                Rm(dest) => {
                    let tray_map = m.backend_handle.get_tray_map_mut();
                    tray_map.remove_tray(&dest);
                    m.module.remove_tray(&dest);
                }
                Update(dest) => {
                    if let Some(tray) = m.backend_handle.get_tray_map().get(&dest).cloned() {
                        m.module.update_tray(&dest, tray.lock().unwrap().deref());
                    }
                }
            };
        });
        let backend_handle = register_tray(s);

        let map_ptr = backend_handle.get_tray_map();
        map_ptr.iter().for_each(|(k, v)| {
            module.add_tray(k.clone(), v.lock().unwrap().deref(), false);
        });

        RefCell::new(TrayCtx {
            module,
            backend_handle,
        })
    });

    TrayCtxRc(rc)
}
