/*
 * playground: a playground for logs and traces, slow enough to follow by eye.
 * Text and commands use the serial port with interrupts, the trace uses SWO.
 *
 * Priorities: sensor 4, command 5, processor 6, blink 7, storage 9.
 * sensor and processor talk: a sample goes one way, an acknowledgement back.
 *
 * Every serial port in the devicetree list "uarts" (node zephyr,user) becomes an
 * instance with its own buffers. What the board reports goes to all of them. A
 * command can come from any, and only that one gets the answer.
 *
 * SPDX-License-Identifier: Apache-2.0
 */

#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <zephyr/drivers/gpio.h>
#include <zephyr/drivers/uart.h>
#include <zephyr/kernel.h>
#include <zephyr/sys/reboot.h>
#include <zephyr/sys/ring_buffer.h>

#if __has_include(<embedlog/trace.h>)
#include <embedlog/trace.h>
#define MARK(text) sys_trace_named_event(text, 0, 0)
#else /* without the trace module: text and commands only */
#define QA_BEGIN(label)
#define QA_END(label)
#define QA_VALUE(label, v)
#define QA_EVENT(label, v)
#define MARK(text)
#endif

#define COMMAND_LEN   32
#define HEARTBEAT_MS  10000
#define CONFLICT_MS   5000
#define HOLD_MS       40 /* how long storage works while it holds the bus */
#define BEFORE_MS     15 /* it starts this long before the sensor wants the bus */
#define EXTRA_MS      100 /* what storage makes the processor do meanwhile */

struct port {
	const struct device *dev;
	struct ring_buf *tx;
	struct k_spinlock lock;
	atomic_t lost;
	size_t rx_len;
	char rx[COMMAND_LEN];
	const char *rx_begin, *rx_end, *tx_begin, *tx_end;
};

struct command {
	struct port *port; /* NULL: the button */
	uint32_t pressed_at;
	char text[COMMAND_LEN];
};

struct work {
	uint32_t number; /* 0: extra work, nothing to log */
	uint32_t centi;
};

#define PORTS DT_PATH(zephyr_user)
#define PORT_BUFFER(node, prop, i) RING_BUF_DECLARE(tx_ring_##i, 2048);
#define PORT(node, prop, i)                                                                        \
	{                                                                                          \
		.dev = DEVICE_DT_GET(DT_PHANDLE_BY_IDX(node, prop, i)),                            \
		.tx = &tx_ring_##i,                                                                \
		.rx_begin = "B:uart" #i "_rx_irq",                                                 \
		.rx_end = "E:uart" #i "_rx_irq",                                                   \
		.tx_begin = "B:uart" #i "_tx_irq",                                                 \
		.tx_end = "E:uart" #i "_tx_irq",                                                   \
	},
DT_FOREACH_PROP_ELEM(PORTS, uarts, PORT_BUFFER)
static struct port ports[] = { DT_FOREACH_PROP_ELEM(PORTS, uarts, PORT) };

static const struct gpio_dt_spec led = GPIO_DT_SPEC_GET(DT_ALIAS(led0), gpios);
static const struct gpio_dt_spec button = GPIO_DT_SPEC_GET(DT_ALIAS(sw0), gpios);

static atomic_t led_ms = ATOMIC_INIT(500); /* 0: off */
static atomic_t log_ms = ATOMIC_INIT(1000); /* 0: off */
static atomic_t conflicts = ATOMIC_INIT(1); /* now and then without being asked */
static atomic_t inversion;
static atomic_t next_sample; /* ms since boot */

K_MUTEX_DEFINE(bus); /* with priority inheritance */
K_SEM_DEFINE(raw_bus, 1, 1); /* without: storage holds this one for "inversion" */
K_SEM_DEFINE(led_changed, 0, 1);
K_SEM_DEFINE(log_changed, 0, 1);
K_SEM_DEFINE(storage_asked, 0, 1);
K_SEM_DEFINE(sample_done, 0, 1);
K_MSGQ_DEFINE(commands, sizeof(struct command), 8, 4);
K_MSGQ_DEFINE(samples, sizeof(struct work), 4, 4);

/* Queue one line, or nothing when it does not fit. The UART interrupt sends it. */
static bool try_say(struct port *port, const char *format, va_list args)
{
	char line[160];
	int len = CLAMP(vsnprintf(line, sizeof(line) - 2, format, args), 0, (int)sizeof(line) - 3);

	line[len++] = '\r';
	line[len++] = '\n';

	k_spinlock_key_t key = k_spin_lock(&port->lock);
	bool fits = ring_buf_space_get(port->tx) >= (uint32_t)len;

	if (fits) {
		ring_buf_put(port->tx, line, len);
	}
	k_spin_unlock(&port->lock, key);
	if (fits) {
		uart_irq_tx_enable(port->dev);
	}
	return fits;
}

/* To every port. A line that does not fit is dropped whole and counted. */
static void say(const char *format, ...)
{
	ARRAY_FOR_EACH_PTR(ports, port) {
		va_list args;

		va_start(args, format);
		if (!try_say(port, format, args)) {
			atomic_inc(&port->lost);
		}
		va_end(args);
	}
}

/* To one port. Waits for room instead of dropping. */
static void answer(struct port *port, const char *format, ...)
{
	bool sent = false;

	while (!sent) {
		va_list args;

		va_start(args, format);
		sent = try_say(port, format, args);
		va_end(args);
		if (!sent) {
			k_sleep(K_MSEC(5));
		}
	}
}

static void receive(struct port *port)
{
	uint8_t c;

	while (uart_fifo_read(port->dev, &c, 1) == 1) {
		if (c != '\r' && c != '\n') {
			if (port->rx_len < sizeof(port->rx) - 1) {
				port->rx[port->rx_len++] = c;
			}
		} else if (port->rx_len > 0) {
			struct command command = { .port = port };

			memcpy(command.text, port->rx, port->rx_len);
			(void)k_msgq_put(&commands, &command, K_NO_WAIT);
			port->rx_len = 0;
		}
	}
}

static void send(struct port *port)
{
	uint8_t *data;
	k_spinlock_key_t key = k_spin_lock(&port->lock);
	uint32_t len = ring_buf_get_claim(port->tx, &data, 16);
	int sent = len > 0 ? uart_fifo_fill(port->dev, data, len) : 0;

	ring_buf_get_finish(port->tx, MAX(sent, 0));
	if (len == 0) {
		uart_irq_tx_disable(port->dev);
	}
	k_spin_unlock(&port->lock, key);
}

/* Zephyr's trace has one row for all interrupts. The spans tell which one it was. */
static void uart_isr(const struct device *dev, void *user)
{
	struct port *port = user;

	uart_irq_update(dev);
	if (uart_irq_rx_ready(dev)) {
		MARK(port->rx_begin);
		receive(port);
		MARK(port->rx_end);
	}
	if (uart_irq_tx_ready(dev)) {
		MARK(port->tx_begin);
		send(port);
		MARK(port->tx_end);
	}
}

static void button_isr(const struct device *port, struct gpio_callback *cb, uint32_t pins)
{
	static int64_t last = -1000;
	struct command press = { .pressed_at = k_cycle_get_32() };

	ARG_UNUSED(port);
	ARG_UNUSED(cb);
	ARG_UNUSED(pins);

	QA_BEGIN("button_irq");
	if (k_uptime_get() - last > 200) { /* not a bounce */
		last = k_uptime_get();
		(void)k_msgq_put(&commands, &press, K_NO_WAIT);
	}
	QA_END("button_irq");
}

/* "fast", "slow", "off" or milliseconds. Returns -1 for anything else. */
static int period(const char *text, int fast, int slow)
{
	char *end;
	long ms = strtol(text, &end, 10);

	if (strcmp(text, "fast") == 0) {
		return fast;
	} else if (strcmp(text, "slow") == 0) {
		return slow;
	} else if (strcmp(text, "off") == 0) {
		return 0;
	}
	return end != text && *end == '\0' && ms >= 20 && ms <= 60000 ? (int)ms : -1;
}

static int number(const char *text, int max)
{
	char *end;
	long n = strtol(text, &end, 10);

	return end != text && *end == '\0' && n >= 1 && n <= max ? (int)n : -1;
}

static void settings(int led_period, int log_period, bool with_conflicts)
{
	atomic_set(&led_ms, led_period);
	atomic_set(&log_ms, log_period);
	atomic_set(&conflicts, with_conflicts);
	k_sem_give(&led_changed);
	k_sem_give(&log_changed);
}

static void answer_status(struct port *port, const char *name)
{
	answer(port, "ok: %s led=%d log=%d conflicts=%s lost=%d up=%u", name, (int)atomic_get(&led_ms),
	    (int)atomic_get(&log_ms), atomic_get(&conflicts) ? "on" : "off",
	    (int)atomic_get(&port->lost), k_uptime_seconds());
}

static void run_command(struct port *port, const char *text)
{
	int n;

	if (strcmp(text, "help") == 0) {
		answer(port, "ok: mode calm|busy|quiet, led|log fast|slow|off|20..60000, status, help");
		answer(port, "ok: burst 1..5000, conflict, inversion, flood 1..1000, reset");
	} else if (strcmp(text, "status") == 0) {
		answer_status(port, "status");
	} else if (strcmp(text, "mode calm") == 0) {
		settings(500, 1000, true);
		answer_status(port, text);
	} else if (strcmp(text, "mode busy") == 0) {
		settings(100, 100, true);
		answer_status(port, text);
	} else if (strcmp(text, "mode quiet") == 0) {
		settings(0, 0, false);
		answer_status(port, text);
	} else if (strncmp(text, "led ", 4) == 0 && (n = period(text + 4, 100, 500)) >= 0) {
		atomic_set(&led_ms, n);
		k_sem_give(&led_changed);
		answer_status(port, text);
	} else if (strncmp(text, "log ", 4) == 0 && (n = period(text + 4, 100, 1000)) >= 0) {
		atomic_set(&log_ms, n);
		k_sem_give(&log_changed);
		answer_status(port, text);
	} else if (strncmp(text, "burst ", 6) == 0 && (n = number(text + 6, 5000)) > 0) {
		for (int i = 1; i <= n; i++) {
			answer(port, "burst: %d/%d", i, n);
		}
		answer(port, "ok: %s", text);
	} else if (strcmp(text, "conflict") == 0 || strcmp(text, "inversion") == 0) {
		if (atomic_get(&log_ms) < 200) {
			answer(port, "error: %s needs log at 200 ms or slower", text);
			return;
		}
		atomic_set(&inversion, text[0] == 'i');
		k_sem_give(&storage_asked);
		answer(port, "ok: %s at the next sample", text);
	} else if (strncmp(text, "flood ", 6) == 0 && (n = number(text + 6, 1000)) > 0) {
		int64_t end = k_uptime_get() + n;
		uint32_t events = 0;

		while (k_uptime_get() < end) {
			QA_EVENT("flood", events);
			events++;
		}
		answer(port, "ok: %s made %u events", text, events);
	} else if (strcmp(text, "reset") == 0) {
		answer(port, "ok: reset");
		k_sleep(K_MSEC(300)); /* let the line and the trace leave */
		sys_reboot(SYS_REBOOT_COLD);
	} else {
		answer(port, "error: unknown command '%s', try help", text);
	}
}

static void command_fn(void *a, void *b, void *c)
{
	static struct gpio_callback callback;
	int64_t heartbeat = HEARTBEAT_MS;
	uint32_t presses = 0;
	struct command command;

	ARRAY_FOR_EACH_PTR(ports, port) {
		uart_irq_callback_user_data_set(port->dev, uart_isr, port);
		uart_irq_rx_enable(port->dev);
	}
	gpio_pin_configure_dt(&button, GPIO_INPUT);
	gpio_init_callback(&callback, button_isr, BIT(button.pin));
	gpio_add_callback(button.port, &callback);
	gpio_pin_interrupt_configure_dt(&button, GPIO_INT_EDGE_TO_ACTIVE);
	say("boot: playground, %d serial port(s), type help", (int)ARRAY_SIZE(ports));

	while (1) {
		if (k_msgq_get(&commands, &command, K_TIMEOUT_ABS_MS(heartbeat)) != 0) {
			QA_EVENT("heartbeat", k_uptime_seconds());
			say("heartbeat: up=%u", k_uptime_seconds());
			heartbeat += HEARTBEAT_MS;
		} else if (command.port == NULL) {
			uint32_t us = k_cyc_to_us_near32(k_cycle_get_32() - command.pressed_at);

			presses++;
			QA_EVENT("button", presses);
			say("button: press=%u woke_after_us=%u", presses, us);
		} else {
			QA_BEGIN("run_command");
			run_command(command.port, command.text);
			QA_END("run_command");
		}
	}
}
K_THREAD_DEFINE(command, 2048, command_fn, NULL, NULL, NULL, 5, 0, 0);

static void blink_fn(void *a, void *b, void *c)
{
	bool on = false;

	gpio_pin_configure_dt(&led, GPIO_OUTPUT_INACTIVE);
	while (1) {
		int ms = atomic_get(&led_ms);

		on = !on && ms > 0;
		gpio_pin_set_dt(&led, on);
		QA_VALUE("led", on);
		say("led: %s", on ? "on" : "off");
		k_sem_take(&led_changed, ms > 0 ? K_MSEC(ms) : K_FOREVER);
	}
}
K_THREAD_DEFINE(blink, 1536, blink_fn, NULL, NULL, NULL, 7, 0, 100);

/* Made-up temperature: a triangle from 20.00 to 29.90 degrees. */
static void sensor_fn(void *a, void *b, void *c)
{
	struct work work = { 0 };
	int64_t next = k_uptime_get();

	while (1) {
		int ms = atomic_get(&log_ms);

		next = MAX(next + ms, k_uptime_get());
		atomic_set(&next_sample, (atomic_val_t)next);
		if (k_sem_take(&log_changed, ms > 0 ? K_TIMEOUT_ABS_MS(next) : K_FOREVER) == 0) {
			next = k_uptime_get();
			continue;
		}

		uint32_t phase = work.number++ % 198;

		work.centi = 2000 + 10 * (phase < 99 ? phase : 198 - phase);
		QA_BEGIN("wait_for_bus");
		k_mutex_lock(&bus, K_FOREVER);
		k_sem_take(&raw_bus, K_FOREVER);
		QA_END("wait_for_bus");
		QA_BEGIN("measure");
		k_busy_wait(2000);
		QA_END("measure");
		k_sem_give(&raw_bus);
		k_mutex_unlock(&bus);
		k_msgq_put(&samples, &work, K_FOREVER);
		k_sem_take(&sample_done, K_FOREVER);
	}
}
K_THREAD_DEFINE(sensor, 1536, sensor_fn, NULL, NULL, NULL, 4, 0, 1000);

static void processor_fn(void *a, void *b, void *c)
{
	struct work work;

	while (1) {
		k_msgq_get(&samples, &work, K_FOREVER);
		if (work.number == 0) {
			QA_BEGIN("extra_work");
			k_busy_wait(EXTRA_MS * 1000);
			QA_END("extra_work");
			continue;
		}
		QA_BEGIN("process");
		k_busy_wait(1000);
		QA_VALUE("temp_centi", work.centi);
		QA_EVENT("sample", work.number);
		say("data: n=%u temp=%u.%02u", work.number, work.centi / 100, work.centi % 100);
		QA_END("process");
		k_sem_give(&sample_done);
	}
}
K_THREAD_DEFINE(processor, 1536, processor_fn, NULL, NULL, NULL, 6, 0, 0);

/*
 * Takes the bus just before the sensor wants it, and gives the processor work.
 * With the mutex, storage inherits the sensor's priority and finishes first.
 * With the semaphore it does not, and the sensor waits for the processor too.
 */
static void storage_fn(void *a, void *b, void *c)
{
	const struct work extra = { 0 };

	while (1) {
		bool asked = k_sem_take(&storage_asked, K_MSEC(CONFLICT_MS)) == 0;
		int ms = atomic_get(&log_ms);

		if (ms < 200 || (!asked && !atomic_get(&conflicts))) {
			continue;
		}
		bool raw = atomic_set(&inversion, 0);
		int64_t start = atomic_get(&next_sample) - BEFORE_MS;

		if (start <= k_uptime_get()) {
			start += ms;
		}
		k_sleep(K_TIMEOUT_ABS_MS(start));
		if (raw) {
			k_sem_take(&raw_bus, K_FOREVER);
		} else {
			k_mutex_lock(&bus, K_FOREVER);
		}
		QA_BEGIN("save");
		k_msgq_put(&samples, &extra, K_NO_WAIT);
		k_busy_wait(HOLD_MS * 1000);
		QA_END("save");
		if (raw) {
			k_sem_give(&raw_bus);
		} else {
			k_mutex_unlock(&bus);
		}
		say("storage: saved, bus held with a %s", raw ? "semaphore" : "mutex");
	}
}
K_THREAD_DEFINE(storage, 1536, storage_fn, NULL, NULL, NULL, 9, 0, 0);
