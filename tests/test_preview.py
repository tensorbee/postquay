from unittest import IsolatedAsyncioTestCase
from preview import Form, Postquay, Input


async def submit(p, *values):
    for i, value in enumerate(values):
        p.app.screen.query_one(f"#f{i}", Input).value = value
    await p.click("#submit")
    await p.pause()


class PreviewTests(IsolatedAsyncioTestCase):
    async def test_isolation_and_pause(self):
        app = Postquay()
        async with app.run_test(size=(110, 32)) as p:
            await p.press("right", "s", "down")
            self.assertTrue(app.current.running)
            self.assertEqual(app.thread, 0)
            await p.press("p")
            self.assertEqual(app.state(app.current)[1], "paused")
            await p.press("p", "up")
            self.assertFalse(app.current.running)
            await p.press("s", "o", "d")
            self.assertEqual(app.current.remote, "open")
            self.assertIn("Reconnect", app.notice)

    async def test_onboarding(self):
        app = Postquay()
        async with app.run_test(size=(80, 24)) as p:
            await p.press("n", *"quay", "enter", *"ops", "enter", "enter")
            self.assertEqual(app.current.name, "quay")
            await p.press("a")
            await submit(p, "ops")
            self.assertEqual(app.current.peers, [])
            await p.press("a")
            await submit(p, "owner")
            self.assertEqual(app.current.peers, ["owner"])
            await p.press("n")
            await submit(p, "../bad", "ops")
            self.assertEqual(len(app.visible), 5)
            await p.press("j")
            await submit(p, "7dc2a502")
            self.assertEqual(app.current.name, "field-notes")
            await p.press("d")
            self.assertIn("administrator", app.notice)
            await p.press("l")
            await submit(p)
            self.assertEqual(len(app.visible), 5)
            self.assertEqual(len(app.channels), 6)

    async def test_removal(self):
        app = Postquay()
        async with app.run_test(size=(98, 32)) as p:
            await p.press("d", "escape")
            self.assertNotIsInstance(app.screen, Form)
            await p.press("d")
            await submit(p, "ARCHIVE payroll 53ba072c")
            self.assertEqual(app.current.remote, "open")
            await p.press("d")
            await submit(p, "ARCHIVE cleanroom 53ba072c")
            await p.press("d")
            self.assertEqual(app.current.remote, "archived")
            await p.press("r")
            self.assertFalse(app.current.running)
            await p.press("d")
            await submit(p, "ARCHIVE cleanroom 53ba072c")
            await p.press("g", "d")
            await submit(p, "PURGE cleanroom 53ba072c")
            self.assertEqual(app.current.name, "payroll")
            self.assertEqual(len(app.visible), 3)

    async def test_layout_and_queued(self):
        app = Postquay()
        async with app.run_test(size=(120, 36)) as p:
            await p.press("down", "down", "l")
            self.assertIn("queued", app.notice)
            await p.resize_terminal(80, 24)
            await p.pause()
            self.assertTrue(app.compact)
            self.assertEqual(app.current.name, "atlas")
            self.assertGreater(app.query_one("#detail").size.height, 8)
