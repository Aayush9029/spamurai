//! The small part of the macOS Accessibility API that this tool needs.

use std::ffi::c_void;

use core_foundation::array::CFArray;
use core_foundation::base::{CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::string::{CFString, CFStringRef};

type AXUIElementRef = *const c_void;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
    fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        name: CFStringRef,
        value: *mut CFTypeRef,
    ) -> i32;
    fn AXUIElementPerformAction(element: AXUIElementRef, action: CFStringRef) -> i32;
    fn AXUIElementSetMessagingTimeout(element: AXUIElementRef, seconds: f32) -> i32;
}

pub fn trusted(prompt: bool) -> bool {
    let options = CFDictionary::from_CFType_pairs(&[(
        CFString::from_static_string("AXTrustedCheckOptionPrompt"),
        CFBoolean::from(prompt),
    )]);
    unsafe { AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) }
}

#[derive(Clone)]
pub struct Element(CFType);

impl Element {
    pub fn application(pid: i32) -> Self {
        unsafe {
            let raw = AXUIElementCreateApplication(pid);
            AXUIElementSetMessagingTimeout(raw, 5.0);
            Self(CFType::wrap_under_create_rule(raw))
        }
    }

    fn attribute(&self, name: &'static str) -> Option<CFType> {
        let mut value: CFTypeRef = std::ptr::null();
        let status = unsafe {
            AXUIElementCopyAttributeValue(
                self.0.as_CFTypeRef(),
                CFString::from_static_string(name).as_concrete_TypeRef(),
                &mut value,
            )
        };
        (status == 0 && !value.is_null()).then(|| unsafe { CFType::wrap_under_create_rule(value) })
    }

    pub fn string(&self, name: &'static str) -> String {
        self.attribute(name).and_then(|v| v.downcast::<CFString>()).map(|s| s.to_string()).unwrap_or_default()
    }

    pub fn role(&self) -> String {
        self.string("AXRole")
    }

    pub fn elements(&self, name: &'static str) -> Vec<Element> {
        self.attribute(name)
            .and_then(|v| v.downcast::<CFArray>())
            .map(|array| {
                array.iter().map(|item| Element(unsafe { CFType::wrap_under_get_rule(*item) })).collect()
            })
            .unwrap_or_default()
    }

    pub fn children(&self) -> Vec<Element> {
        self.elements("AXChildren")
    }

    pub fn element(&self, name: &'static str) -> Option<Element> {
        self.attribute(name).map(Element)
    }

    fn perform(&self, action: &str) -> bool {
        unsafe {
            AXUIElementPerformAction(self.0.as_CFTypeRef(), CFString::new(action).as_concrete_TypeRef()) == 0
        }
    }

    pub fn press(&self) -> bool {
        self.perform("AXPress")
    }

    /// Depth-first search that does not enter an element when `skip` returns true.
    pub fn find(
        &self,
        skip: &dyn Fn(&Element) -> bool,
        matches: &dyn Fn(&Element) -> bool,
    ) -> Option<Element> {
        if matches(self) {
            return Some(self.clone());
        }
        if skip(self) {
            return None;
        }
        self.children().iter().find_map(|c| c.find(skip, matches))
    }
}
