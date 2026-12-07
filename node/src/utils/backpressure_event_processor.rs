use rsnano_core::utils::BackpressureReceiver;
use alloc::string::String;
use kernel_common::async_rt;

pub(crate) trait BackpressureEventProcessor<T> {
    fn cool_down(&mut self);
    fn recovered(&mut self);
    fn process(&mut self, event: T);
}

pub(crate) fn spawn_backpressure_processor<T, I>(
    _thread_name: impl Into<String>,
    receiver: BackpressureReceiver<I>,
    mut processor: T,
) where
    I: Send + 'static,
    T: BackpressureEventProcessor<I> + Send + 'static,
{
    async_rt::spawn(async move {
        let mut previous_cooldown_state = false;
        loop {
            // Always check if we need to cool down or recover, even if the queue is empty
            let current_cooldown = receiver.should_cool_down();
            if current_cooldown != previous_cooldown_state {
                if current_cooldown {
                    processor.cool_down();
                } else {
                    processor.recovered();
                }
                previous_cooldown_state = current_cooldown;
            }

            let batch_limit = if current_cooldown { 64 } else { 16 };
            let slice_start = kernel_common::clint::mtime();
            let slice_budget = kernel_common::clint::FREQ / 200; // 5 ms cooperative slice
            let on_hart0 = kernel_common::uart::current_hart_id() == 0;
            let mut processed = 0usize;
            while processed < batch_limit {
                if let Ok(event) = receiver.try_recv() {
                    processor.process(event);
                    processed += 1;
                    let now = kernel_common::clint::mtime();
                    if on_hart0 {
                        kernel_common::watchdog::heartbeat_hart0(now);
                    }
                    if now.wrapping_sub(slice_start) >= slice_budget {
                        break;
                    }
                } else {
                    break;
                }
            }
            if processed > 0 {
                async_rt::yield_now().await;
            } else if receiver.is_disconnected() {
                break;
            } else {
                receiver.wait_for_data().await;
            }
        }
    });
}
