/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ffi::CString;

use js::context::JSContext;
use js::jsapi::{GetObjectRealmOrNull, SetRealmLocaleOverride, SetRealmTimezoneOverride};
use js::realm::AutoRealm;
use script_bindings::reflector::DomObject;
use servo_config::pref;

pub(crate) fn enter_auto_realm<'cx>(
    cx: &'cx mut JSContext,
    object: &impl DomObject,
) -> AutoRealm<'cx> {
    script_bindings::realms::enter_auto_realm::<crate::DomTypeHolder>(cx, object)
}

/// Apply the profile's normalized locale and optional timezone override to a new realm.
/// This keeps `navigator.language`, `Accept-Language`, and JavaScript `Intl`/`Date`
/// behavior consistent across windows, workers, service workers, and worklets.
#[expect(unsafe_code)]
pub(crate) fn apply_realm_intl_overrides(global: &impl DomObject) {
    let Ok(locale) = CString::new(net_traits::get_current_locale().0.clone()) else {
        return;
    };
    let timezone = pref!(intl_timezone_override);
    let timezone = if timezone.is_empty() {
        None
    } else {
        CString::new(timezone).ok()
    };
    let realm = unsafe { GetObjectRealmOrNull(global.reflector().get_jsobject().get()) };
    if realm.is_null() {
        return;
    }
    unsafe {
        SetRealmLocaleOverride(realm, locale.as_ptr());
        if let Some(timezone) = timezone {
            SetRealmTimezoneOverride(realm, timezone.as_ptr());
        }
    }
}
