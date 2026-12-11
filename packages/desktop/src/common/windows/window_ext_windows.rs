use anyhow::Context;
use tauri::{PhysicalPosition, PhysicalSize, Runtime, Window};
use windows::Win32::{
  Foundation::{HWND, LPARAM, LRESULT, WPARAM},
  Graphics::Gdi::{
    CombineRgn, CreateRectRgn, DeleteObject, SetWindowRgn, HRGN, RGN_OR,
  },
  UI::{
    Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
    WindowsAndMessaging::{
      GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, GWL_STYLE,
      WM_NCACTIVATE, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW, WS_VISIBLE,
    },
  },
};

use super::app_bar;
use crate::widget_pack::DockEdge;

/// Identifies the subclass that stops a window with a region from being
/// drawn over by its frame.
const REGION_SUBCLASS_ID: usize = 1;

pub trait WindowExtWindows {
  fn set_tool_window(&self, enable: bool) -> anyhow::Result<()>;

  fn allocate_app_bar(
    &self,
    size: PhysicalSize<i32>,
    position: PhysicalPosition<i32>,
    edge: DockEdge,
  ) -> anyhow::Result<(PhysicalSize<i32>, PhysicalPosition<i32>)>;

  fn deallocate_app_bar(&self) -> anyhow::Result<()>;

  /// Limits the window to the given rectangles, relative to its top-left
  /// corner. Outside them, it neither draws nor takes mouse input. `None`
  /// restores the whole window.
  fn set_window_region(
    &self,
    rects: Option<&[(PhysicalPosition<i32>, PhysicalSize<i32>)]>,
  ) -> anyhow::Result<()>;
}

impl<R: Runtime> WindowExtWindows for Window<R> {
  fn set_tool_window(&self, enable: bool) -> anyhow::Result<()> {
    let handle = self.hwnd().context("Failed to get window handle.")?;

    // Normally one would add the `WS_EX_TOOLWINDOW` style and remove the
    // `WS_EX_APPWINDOW` style to hide a window from the taskbar. Oddly
    // enough, this was causing the `WS_EX_APPWINDOW` style to be
    // preserved unless fully overwriting the extended window style.
    unsafe {
      match enable {
        true => SetWindowLongPtrW(
          HWND(handle.0 as _),
          GWL_EXSTYLE,
          WS_EX_TOOLWINDOW.0 as isize,
        ),
        false => SetWindowLongPtrW(
          HWND(handle.0 as _),
          GWL_EXSTYLE,
          WS_EX_APPWINDOW.0 as isize,
        ),
      }
    };

    Ok(())
  }

  fn allocate_app_bar(
    &self,
    size: PhysicalSize<i32>,
    position: PhysicalPosition<i32>,
    edge: DockEdge,
  ) -> anyhow::Result<(PhysicalSize<i32>, PhysicalPosition<i32>)> {
    let handle = self.hwnd().context("Failed to get window handle.")?;
    app_bar::create_app_bar(handle.0 as _, size, position, edge)
  }

  fn deallocate_app_bar(&self) -> anyhow::Result<()> {
    let handle = self.hwnd().context("Failed to get window handle.")?;
    app_bar::remove_app_bar(handle.0 as _)
  }

  fn set_window_region(
    &self,
    rects: Option<&[(PhysicalPosition<i32>, PhysicalSize<i32>)]>,
  ) -> anyhow::Result<()> {
    let handle = self.hwnd().context("Failed to get window handle.")?;
    let hwnd = HWND(handle.0 as _);

    let Some(rects) = rects else {
      unsafe {
        SetWindowRgn(hwnd, HRGN::default(), true);
        let _ = RemoveWindowSubclass(
          hwnd,
          Some(region_subclass_proc),
          REGION_SUBCLASS_ID,
        );
      }
      return Ok(());
    };

    unsafe {
      let _ = SetWindowSubclass(
        hwnd,
        Some(region_subclass_proc),
        REGION_SUBCLASS_ID,
        0,
      );

      let region = CreateRectRgn(0, 0, 0, 0);
      for (position, size) in rects {
        let rect = CreateRectRgn(
          position.x,
          position.y,
          position.x + size.width,
          position.y + size.height,
        );
        CombineRgn(region, region, rect, RGN_OR);
        let _ = DeleteObject(rect);
      }

      // The system owns the region once it's set.
      if SetWindowRgn(hwnd, region, true) == 0 {
        let _ = DeleteObject(region);
        anyhow::bail!("Failed to set window region.");
      }
    }

    Ok(())
  }
}

/// A window with a region gets its frame drawn by Windows instead of DWM,
/// which paints a title bar over the window whenever it's activated or
/// deactivated. Without `WS_VISIBLE` for the moment, the default handling
/// paints nothing, and the rest of it still runs.
unsafe extern "system" fn region_subclass_proc(
  hwnd: HWND,
  msg: u32,
  wparam: WPARAM,
  lparam: LPARAM,
  _id: usize,
  _data: usize,
) -> LRESULT {
  if msg != WM_NCACTIVATE {
    return DefSubclassProc(hwnd, msg, wparam, lparam);
  }

  let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
  SetWindowLongPtrW(hwnd, GWL_STYLE, style & !(WS_VISIBLE.0 as isize));
  let result = DefSubclassProc(hwnd, msg, wparam, lparam);
  SetWindowLongPtrW(hwnd, GWL_STYLE, style);
  result
}
