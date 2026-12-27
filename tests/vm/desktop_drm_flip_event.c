/* SPDX-License-Identifier: MIT */
/* Build with cc tests/vm/desktop_drm_flip_event.c -o /tmp/test-flip-event. */
#include <assert.h>
#include <sys/socket.h>

#define main desktop_drm_smoke_main
#include "../../tools/desktop_drm_smoke.c"
#undef main

int main(void)
{
	const uint64_t cookie = 0x1122334455667788ULL;
	const uint32_t crtc_id = 79;
	struct drm_event_vblank events[] = {
		{ .base = { DRM_EVENT_VBLANK, sizeof(events[0]) }, .user_data = cookie, .crtc_id = crtc_id },
		{ .base = { DRM_EVENT_FLIP_COMPLETE, sizeof(events[0]) }, .user_data = 1, .crtc_id = crtc_id },
		{ .base = { DRM_EVENT_FLIP_COMPLETE, sizeof(events[0]) }, .user_data = cookie, .crtc_id = 41 },
		{ .base = { DRM_EVENT_FLIP_COMPLETE, sizeof(events[0]) }, .user_data = cookie, .crtc_id = crtc_id },
	};
	int fds[2];

	assert(socketpair(AF_UNIX, SOCK_SEQPACKET, 0, fds) == 0);
	/* Neither vblank, another cookie nor the same cookie from another CRTC counts. */
	assert(write(fds[0], events, 3 * sizeof(events[0])) == 3 * sizeof(events[0]));
	assert(!wait_drm_flip_event(fds[1], 10, cookie, crtc_id));

	/* All events already queued in a single DRM read. */
	assert(write(fds[0], events, sizeof(events)) == sizeof(events));
	assert(wait_drm_flip_event(fds[1], 100, cookie, crtc_id));

	/* The requested event is the only one in a later read. */
	assert(write(fds[0], events, 3 * sizeof(events[0])) == 3 * sizeof(events[0]));
	assert(write(fds[0], &events[3], sizeof(events[3])) == sizeof(events[3]));
	assert(wait_drm_flip_event(fds[1], 100, cookie, crtc_id));

	/* All supported kernels supply the CRTC ID. */
	events[2].crtc_id = 0;
	assert(write(fds[0], &events[2], sizeof(events[2])) == sizeof(events[2]));
	assert(!wait_drm_flip_event(fds[1], 10, cookie, crtc_id));
	close(fds[0]);
	assert(!wait_drm_flip_event(fds[1], 100, cookie, crtc_id));
	close(fds[1]);
	return 0;
}
