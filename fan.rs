use colored::Colorize;
use lazy_static::lazy_static;
use std::{
    sync::atomic::{AtomicI64, Ordering},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use tauri::{Emitter, State, Window};
use tracing::{error, info, instrument};

use crate::plug::struct_set::TIME;
use crate::plug::struct_set::{ApiFan, FanControlState};

// 使用 lazy_static 确保多线程之间安全共享上一次发送的转速缓存，规避生命周期报错
lazy_static! {
    static ref LAST_SENT_LEFT: AtomicI64 = AtomicI64::new(0);
    static ref LAST_SENT_RIGHT: AtomicI64 = AtomicI64::new(0);
}

pub fn fan_init() {
    ApiFan::init().set_fan_control();
    info!("{}", "风扇初始化成功".green());
}

pub fn fan_reset() {
    ApiFan::init().set_fan_auto();
    info!("{}", "风扇状态重置".red());
}

pub fn fan_set(left: i64, right: i64, driver: &ApiFan) {
    #[cfg(windows)]
    let (l, r) = (left * 2, right * 2);
    #[cfg(unix)]
    let (mut l, mut r): (i64, i64) = ((2.55 * left as f64) as i64, (2.55 * right as f64) as i64);
    #[cfg(unix)]
    if l >= 254 {
        l = 255
    }
    #[cfg(unix)]
    if r >= 254 {
        r = 255
    }

    // 【核心防抽风机制 1】：增量防抖过滤
    // 如果温度非常平稳，计算出的风扇目标转速变动小于 3%，则直接拦截，不向底层 WMI 下发重复指令
    // 这能极大减轻 Windows WMI 通道负载，防止硬件 EC 忙不过来而突然“保护性拉满”
    let old_l = LAST_SENT_LEFT.load(Ordering::Relaxed);
    let old_r = LAST_SENT_RIGHT.load(Ordering::Relaxed);
    if (left - old_l).abs() < 3 && (right - old_r).abs() < 3 && old_l != 0 && old_r != 0 {
        return;
    }

    LAST_SENT_LEFT.store(left, Ordering::Relaxed);
    LAST_SENT_RIGHT.store(right, Ordering::Relaxed);

    info!(
        "FAN_L: {}% / FAN_R: {}% OUT: {} / {} {}",
        left,
        right,
        l,
        r,
        driver.set_fan(l, r)
    );
}

/// 计算风扇百分比速度
pub fn speed_handle(temp_old: i64, speed_old: i64, temp: i64, speed: i64, temp_now: i64) -> i64 {
    info!(
        "temp_old: {:?}, speed_old: {:?}, temp: {:?}, speed: {:?}, temp_now: {:?}",
        temp_old, speed_old, temp, speed, temp_now
    );
    if temp == temp_old {
        return speed_old;
    } // 规避除以 0 崩溃的极端隐患
    speed_old + ((speed - speed_old) * (temp_now - temp_old) / (temp - temp_old))
}

pub fn cpu_temp(left_data: &serde_json::Value, right_data: &serde_json::Value, driver: &ApiFan) {
    let cpu_out = driver.get_cpu_temp();
    let gpu_out = driver.get_gpu_temp();

    // 【核心防抽风机制 2】：彻底删除原版在此处的 `if mode == 2` 大周期 sleep 反复切换硬核逻辑。
    // 移除了这个逻辑，就消除了正常温度下风扇突然莫名其妙全速起飞的最大祸根。

    if cpu_out > 95 || gpu_out > 95 {
        fan_set(100, 100, driver);
        thread::sleep(Duration::from_secs(4 * TIME as u64));
        return;
    } else if cpu_out < 0 || gpu_out < 0 {
        error!("温度读取异常, cpu: {:?}, gpu: {:?}", cpu_out, gpu_out);
        return;
    }

    let (mut temp_old_l, mut speed_old_l) = (0i64, 0i64);
    let (mut temp_old_r, mut speed_old_r) = (0i64, 0i64);
    let (mut handle_left, mut handle_right) = (0i64, 0i64);

    if let (Some(left), Some(right)) = (left_data.as_array(), right_data.as_array()) {
        for l_ in left {
            if let (Some(temp_left), Some(speed_left)) = (
                l_.get("temperature").and_then(|v| v.as_i64()),
                l_.get("speed").and_then(|v| v.as_i64()),
            ) {
                if temp_left >= cpu_out {
                    handle_left =
                        speed_handle(temp_old_l, speed_old_l, temp_left, speed_left, cpu_out);
                    break;
                }
                temp_old_l = temp_left;
                speed_old_l = speed_left;
            }
        }
        for r_ in right {
            if let (Some(temp_right), Some(speed_right)) = (
                r_.get("temperature").and_then(|v| v.as_i64()),
                r_.get("speed").and_then(|v| v.as_i64()),
            ) {
                if temp_right >= gpu_out {
                    handle_right =
                        speed_handle(temp_old_r, speed_old_r, temp_right, speed_right, gpu_out);
                    break;
                }
                temp_old_r = temp_right;
                speed_old_r = speed_right;
            }
        }
        fan_set(handle_left, handle_right, driver);
        thread::sleep(Duration::from_secs(3 * TIME as u64));
    }
}

#[instrument]
#[tauri::command]
pub async fn get_fan_speeds(window: Window) {
    thread::spawn(move || {
        info!("推送风扇信息");
        let driver = ApiFan::init();
        loop {
            thread::sleep(Duration::from_secs_f64(2.5 * TIME as f64));
            if match window.is_visible() {
                Ok(visible) => !visible,
                Err(_) => false,
            } {
                continue;
            }
            let speed = driver.get_fan_speeds();
            if speed.left_fan_speed < 0
                || speed.right_fan_speed < 0
                || speed.left_temp < 0
                || speed.right_temp < 0
            {
                error!("speed: {:?}", speed);
            } else {
                info!("speed: {:?}", speed);
            }
            let _ = window.emit("get-fan-speeds", speed);
        }
    });
}

#[instrument]
#[tauri::command]
pub fn start_fan_control(fan_data: serde_json::Value, state: State<FanControlState>) {
    let is_running = Arc::clone(&state.is_running);
    if *is_running.lock().unwrap() {
        error!("Fan control is already running.");
        return;
    }
    *is_running.lock().unwrap() = true;

    // 安全地克隆 JSON 内部数据到新线程中，彻底规避生命周期借用检查报错（Borrow Checker）
    let left_fan_cfg = fan_data
        .get("left_fan")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let right_fan_cfg = fan_data
        .get("right_fan")
        .cloned()
        .unwrap_or(serde_json::Value::Null);

    thread::spawn(move || {
        let driver = ApiFan::init();

        // 【核心防满速机制 3】：启动时进行静默快速接管。
        // 如果当前是自动模式(2)，迅速拨到控制模式(1)，不给底层 EC 留出大周期的控制真空期，
        // 从而极大地缩短甚至消除“启动软件时风扇先满速啸叫几秒”的硬件现象。
        if driver.get_fan_mode() == 2 {
            driver.set_fan_control();
            // 轻轻等待 200 毫秒给硬件一个响应缓冲，而不是无脑 sleep 几秒
            thread::sleep(Duration::from_millis(200));
        }

        while *is_running.lock().unwrap() {
            // 【核心防抽风机制 4】：如果在后台运行中，控制权偶尔被系统原厂服务强行刷回自动（Mode 2）
            // 在这里进行轻量化、非阻塞地静默回拨。既不阻断测温流程，也不会引发风扇转速脉冲突变。
            if driver.get_fan_mode() == 2 {
                driver.set_fan_control();
                thread::sleep(Duration::from_millis(100));
            }
            info!("---------------------------------------------------------------");
            cpu_temp(&left_fan_cfg, &right_fan_cfg, &driver);
        }
        info!("---------------------------------------------------------------");
    });
}

#[tauri::command]
pub fn stop_fan_control(state: State<FanControlState>) {
    let mut is_running = state.is_running.lock().unwrap();
    *is_running = false;
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(2 * TIME as u64));
        fan_reset();
        // 停止控制时，归零发送寄存器缓存
        LAST_SENT_LEFT.store(0, Ordering::Relaxed);
        LAST_SENT_RIGHT.store(0, Ordering::Relaxed);
    });
    info!("{}", "Fan control stopped.".green());
}
