use crate::audio::AudioCmd;
use crate::storage::BookEntry;
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};

static CMD_TX: OnceLock<Mutex<Sender<AudioCmd>>> = OnceLock::new();

pub fn register_sender(tx: Sender<AudioCmd>) {
    if let Some(m) = CMD_TX.get() {
        if let Ok(mut guard) = m.lock() {
            *guard = tx;
        }
    } else {
        let _ = CMD_TX.set(Mutex::new(tx));
    }
}

#[cfg(target_os = "android")]
fn send_cmd(cmd: AudioCmd) {
    if let Some(m) = CMD_TX.get() {
        if let Ok(guard) = m.lock() {
            let _ = guard.send(cmd);
        }
    }
}

#[cfg(target_os = "android")]
#[no_mangle]
pub extern "system" fn Java_com_audiobook_p2pplayer_PlaybackService_nativeOnAction(
    _env: jni::JNIEnv,
    _class: jni::objects::JClass,
    action: jni::sys::jint,
    arg: jni::sys::jlong,
) {
    crate::audio::android_log(&format!("PlaybackService nativeOnAction: action={}, arg={}", action, arg));
    let cmd = match action {
        1 => Some(AudioCmd::Play),
        2 => Some(AudioCmd::Pause),
        3 => Some(AudioCmd::TogglePlay),
        4 => Some(AudioCmd::SkipDeltaMs(-15_000)),
        5 => Some(AudioCmd::SkipDeltaMs(15_000)),
        6 if arg >= 0 => Some(AudioCmd::SeekMs(arg as u64)),
        8 => Some(AudioCmd::ResetSleepTimer),
        _ => None,
    };
    if let Some(c) = cmd {
        send_cmd(c);
    }
}

#[cfg(target_os = "android")]
mod imp {
    use super::*;
    use jni::objects::{JClass, JObject, JValue};
    use jni::JNIEnv;

    fn with_service_class<F>(f: F)
    where
        F: for<'a> FnOnce(&mut JNIEnv<'a>, &JObject<'a>, &JClass<'a>) -> jni::errors::Result<()>,
    {
        let ctx = ndk_context::android_context();
        let vm_ptr = ctx.vm();
        let obj_ptr = ctx.context();
        if vm_ptr.is_null() || obj_ptr.is_null() {
            return;
        }
        let Ok(vm) = (unsafe { jni::JavaVM::from_raw(vm_ptr.cast()) }) else {
            return;
        };
        let Ok(mut env) = vm.attach_current_thread() else {
            return;
        };
        let context = unsafe { JObject::from_raw(obj_ptr.cast()) };
        let res = (|| -> jni::errors::Result<()> {
            let loader = env.call_method(&context, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])?.l()?;
            let cls_name = env.new_string("com.audiobook.p2pplayer.PlaybackService")?;
            let cls_obj = env.call_method(
                &loader,
                "loadClass",
                "(Ljava/lang/String;)Ljava/lang/Class;",
                &[JValue::Object(&cls_name)],
            )?.l()?;
            let cls = JClass::from(cls_obj);
            f(&mut env, &context, &cls)
        })();
        if let Err(e) = res {
            let _ = env.exception_clear();
            crate::audio::android_log(&format!("android_media JNI error: {:?}", e));
        }
        std::mem::forget(context);
    }

    pub fn sync_metadata(book: &BookEntry, cover_bytes: Option<&[u8]>) {
        let title = book.title.clone();
        let artist = if !book.author.is_empty() && !book.narrator.is_empty() {
            format!("{} • {}", book.author, book.narrator)
        } else if !book.author.is_empty() {
            book.author.clone()
        } else {
            book.narrator.clone()
        };
        let dur = book.total_duration_ms as i64;
        with_service_class(|env, ctx, cls| {
            let j_title = env.new_string(&title)?;
            let j_artist = env.new_string(&artist)?;
            let j_bytes = match cover_bytes {
                Some(b) if !b.is_empty() => env.byte_array_from_slice(b)?.into(),
                _ => JObject::null(),
            };
            env.call_static_method(
                cls,
                "updateMetadata",
                "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;J[B)V",
                &[
                    JValue::Object(ctx),
                    JValue::Object(&j_title),
                    JValue::Object(&j_artist),
                    JValue::Long(dur),
                    JValue::Object(&j_bytes),
                ],
            )?;
            Ok(())
        });
    }

    pub fn set_p2p_active(active: bool) {
        with_service_class(|env, ctx, cls| {
            env.call_static_method(
                cls,
                "setP2pActive",
                "(Landroid/content/Context;Z)V",
                &[JValue::Object(ctx), JValue::Bool(if active { 1 } else { 0 })],
            )?;
            Ok(())
        });
    }

    pub fn set_multicast_lock(acquire: bool) {
        with_service_class(|env, ctx, cls| {
            env.call_static_method(
                cls,
                "setMulticastLock",
                "(Landroid/content/Context;Z)V",
                &[JValue::Object(ctx), JValue::Bool(if acquire { 1 } else { 0 })],
            )?;
            Ok(())
        });
    }

    pub fn is_external_power() -> bool {
        let mut plugged = false;
        with_service_class(|env, ctx, cls| {
            let res = env.call_static_method(cls, "isExternalPowerConnected", "(Landroid/content/Context;)Z", &[JValue::Object(ctx)])?;
            plugged = res.z()?;
            Ok(())
        });
        plugged
    }

    pub fn sync_playback_state(is_playing: bool, pos_ms: u64, speed: f32) {
        with_service_class(|env, ctx, cls| {
            env.call_static_method(
                cls,
                "updatePlaybackState",
                "(Landroid/content/Context;ZJF)V",
                &[
                    JValue::Object(ctx),
                    JValue::Bool(if is_playing { 1 } else { 0 }),
                    JValue::Long(pos_ms as i64),
                    JValue::Float(speed),
                ],
            )?;
            Ok(())
        });
    }

    pub fn set_sleep_timer_active(active: bool) {
        with_service_class(|env, ctx, cls| {
            env.call_static_method(
                cls,
                "setSleepTimerActive",
                "(Landroid/content/Context;Z)V",
                &[JValue::Object(ctx), JValue::Bool(if active { 1 } else { 0 })],
            )?;
            Ok(())
        });
    }

    pub fn request_battery_optimization_exemption() {
        with_service_class(|env, ctx, cls| {
            env.call_static_method(
                cls,
                "requestBatteryOptimizationExemption",
                "(Landroid/content/Context;)V",
                &[JValue::Object(ctx)],
            )?;
            Ok(())
        });
    }
}

#[cfg(not(target_os = "android"))]
mod imp {
    use super::*;
    pub fn sync_metadata(_book: &BookEntry, _cover_bytes: Option<&[u8]>) {}
    pub fn set_p2p_active(_active: bool) {}
    pub fn set_multicast_lock(_acquire: bool) {}
    pub fn is_external_power() -> bool { true }
    pub fn sync_playback_state(_is_playing: bool, _pos_ms: u64, _speed: f32) {}
    pub fn set_sleep_timer_active(_active: bool) {}
    pub fn request_battery_optimization_exemption() {}
}

pub use imp::{
    is_external_power, request_battery_optimization_exemption, set_multicast_lock, set_p2p_active,
    set_sleep_timer_active, sync_metadata, sync_playback_state,
};
