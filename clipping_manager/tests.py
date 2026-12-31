from datetime import datetime, timedelta
from importlib import import_module
from io import StringIO
from smtplib import SMTPSenderRefused
from types import SimpleNamespace
from unittest.mock import patch

from django.contrib.auth import get_user_model
from django.contrib.messages.storage.fallback import FallbackStorage
from django.contrib.sessions.backends.db import SessionStore
from django.core import mail
from django.core.mail.backends.locmem import EmailBackend
from django.core.management import call_command
from django.db import connection
from django.http import Http404
from django.template.loader import render_to_string
from django.test import Client, RequestFactory, SimpleTestCase, TestCase
from django.utils import timezone

from clipping_manager.models import Book, Clipping, DonationConfig, EmailDelivery
from clipping_manager.models.email_delivery import MAX_HIGHLIGHTS_PER_MAIL
from clipping_manager.views import AdminStatisticsView, DailyEmailDeliveryView, DeleteAccountView, DeleteClipping, \
    UnsubscribeView


def html_body(message):
    return message.alternatives[0][0]


class RandomClippingMailTemplateTests(SimpleTestCase):

    def render_mail(self, **context):
        clipping = SimpleNamespace(
            content='A highlighted passage.',
            book=SimpleNamespace(title='Example Book'),
        )
        default_context = {
            'clippings': [clipping],
        }
        default_context.update(context)

        return render_to_string('clipping_manager/email/random_clipping_mail.html', default_context)

    def test_donation_progress_is_hidden_by_default(self):
        html = self.render_mail()

        self.assertNotIn('background-color: #FF813F', html)
        self.assertNotIn('width="65%"', html)
        self.assertIn('href="https://reading-notes.com/en/support/"', html)

    def test_email_content_is_rendered_in_donation_section(self):
        html = self.render_mail(
            donation_email_content='<h1>Support <strong>Kindle Clippings</strong></h1><p>Help keep the project <em>alive</em>.</p>',
            show_donation_request=True,
        )

        self.assertIn('<title>Your Kindle Highlights</title>', html)
        self.assertNotIn('<h1 class="headline">Your Kindle Highlights Of Today</h1>', html)
        self.assertIn('<h1>Support <strong>Kindle Clippings</strong></h1>', html)
        self.assertIn('<p>Help keep the project <em>alive</em>.</p>', html)

    def test_donation_progress_renders_goal_and_percentage(self):
        html = self.render_mail(
            show_donation_request=True,
            donation_goal_amount='€500',
            donation_progress_percentage=65,
        )

        self.assertIn('<strong style="color: #333333;">65%</strong> of €500 goal', html)
        self.assertIn('width="65%"', html)
        self.assertIn('background-color: #FF813F', html)
        self.assertNotIn('Donation goal:', html)


class DonationConfigFrequencyTests(SimpleTestCase):

    def setUp(self):
        self.now = timezone.make_aware(datetime(2026, 3, 31, 12), timezone.utc)

    def test_never_and_every_email_frequencies(self):
        config = DonationConfig(request_frequency=DonationConfig.FREQUENCY_NEVER)
        self.assertFalse(config.should_show_request(None, now=self.now))

        config.request_frequency = DonationConfig.FREQUENCY_EVERY_EMAIL
        self.assertTrue(config.should_show_request(self.now, now=self.now))

    def test_weekly_frequency_is_due_after_seven_days(self):
        config = DonationConfig(request_frequency=DonationConfig.FREQUENCY_WEEKLY)

        self.assertFalse(config.should_show_request(self.now - timedelta(days=6), now=self.now))
        self.assertTrue(config.should_show_request(self.now - timedelta(days=7), now=self.now))

    def test_monthly_frequency_uses_calendar_month(self):
        config = DonationConfig(request_frequency=DonationConfig.FREQUENCY_MONTHLY)
        february_end = timezone.make_aware(datetime(2026, 2, 28, 12), timezone.utc)

        self.assertTrue(config.should_show_request(
            timezone.make_aware(datetime(2026, 1, 31, 12), timezone.utc),
            now=february_end,
        ))
        self.assertFalse(config.should_show_request(
            february_end,
            now=timezone.make_aware(datetime(2026, 3, 27, 12), timezone.utc),
        ))
        self.assertTrue(config.should_show_request(
            february_end,
            now=timezone.make_aware(datetime(2026, 3, 28, 12), timezone.utc),
        ))


class EmailDeliveryDonationTests(TestCase):

    def test_random_highlights_email_uses_global_donation(self):
        user = get_user_model().objects.create_user(
            username='reader@example.com',
            email='reader@example.com',
            password='password',
        )
        book = Book.objects.create(user=user, title='Example Book')
        Clipping.objects.create(user=user, book=book, content='A highlighted passage.')
        delivery = EmailDelivery.objects.create(user=user)
        DonationConfig.objects.create(
            email_content='<h1>Support <strong>Kindle Clippings</strong></h1><p>Help keep the project <em>alive</em>.</p>',
            request_frequency=DonationConfig.FREQUENCY_WEEKLY,
            goal_amount='€500',
            progress_percentage=65,
        )

        success = delivery.send_random_highlights_per_mail()

        self.assertTrue(success)
        delivery.refresh_from_db()
        self.assertIsNotNone(delivery.donation_request_last_sent_at)
        self.assertEqual(len(mail.outbox), 1)
        self.assertEqual(mail.outbox[0].subject, 'Your Daily Kindle Highlights')
        self.assertIn('<p>Help keep the project <em>alive</em>.</p>', html_body(mail.outbox[0]))
        self.assertIn('<strong style="color: #333333;">65%</strong> of €500 goal', html_body(mail.outbox[0]))
        self.assertIn('width="65%"', html_body(mail.outbox[0]))
        self.assertIn('href="https://reading-notes.com/en/support/"', html_body(mail.outbox[0]))
        self.assertIn('href="https://reading-notes.com/"', html_body(mail.outbox[0]))

    def test_random_highlights_email_omits_donation_before_frequency_is_due(self):
        user = get_user_model().objects.create_user(
            username='recent-reader@example.com',
            email='recent-reader@example.com',
            password='password',
        )
        book = Book.objects.create(user=user, title='Example Book')
        Clipping.objects.create(user=user, book=book, content='A highlighted passage.')
        donation_sent_at = timezone.now()
        delivery = EmailDelivery.objects.create(
            user=user,
            donation_request_last_sent_at=donation_sent_at,
        )
        DonationConfig.objects.create(
            email_content='<h1>Support Kindle Clippings</h1>',
            request_frequency=DonationConfig.FREQUENCY_WEEKLY,
            goal_amount='€500',
            progress_percentage=65,
        )

        success = delivery.send_random_highlights_per_mail()

        self.assertTrue(success)
        delivery.refresh_from_db()
        self.assertEqual(delivery.donation_request_last_sent_at, donation_sent_at)
        self.assertNotIn('Support Kindle Clippings', html_body(mail.outbox[0]))
        self.assertNotIn('background-color: #FF813F', html_body(mail.outbox[0]))
        self.assertIn('href="https://reading-notes.com/en/support/"', html_body(mail.outbox[0]))


class DonationPositionTests(TestCase):

    def test_share_of_requests_above_the_highlights(self):
        config = DonationConfig(show_above_percentage=30)
        with patch('clipping_manager.models.donation_config.randrange', side_effect=range(100)):
            self.assertEqual(sum(config.should_show_above() for _ in range(100)), 30)

    def test_percentage_is_limited(self):
        DonationConfig.objects.create(show_above_percentage=120)
        self.assertEqual(DonationConfig.current().show_above_percentage, 100)

    def test_position_in_the_mail(self):
        user = get_user_model().objects.create_user(username='reader', email='reader@example.com')
        book = Book.objects.create(user=user, title='Example Book')
        Clipping.objects.create(user=user, book=book, content='A highlighted passage.')
        delivery = EmailDelivery.objects.create(user=user)

        for percentage, frequency, is_above in (
            (100, DonationConfig.FREQUENCY_EVERY_EMAIL, True),
            (0, DonationConfig.FREQUENCY_EVERY_EMAIL, False),
            (100, DonationConfig.FREQUENCY_NEVER, False),  # Only the button is shown, always below
        ):
            DonationConfig(goal_amount='€500', request_frequency=frequency, show_above_percentage=percentage).save()
            self.assertTrue(delivery.send_random_highlights_per_mail())
            message = mail.outbox[-1]
            for body in (message.body, html_body(message)):
                self.assertEqual(body.count('/en/support/'), 1)
                self.assertEqual('€500' in body, frequency != DonationConfig.FREQUENCY_NEVER)
                self.assertEqual(body.index('/en/support/') < body.index('A highlighted passage.'), is_above)


class EmailDeliveryRunTests(TestCase):

    def create_delivery(self, name, clippings=1, **kwargs):
        user = get_user_model().objects.create_user(username=name, email=f'{name}@example.com')
        book = Book.objects.create(user=user, title='Example Book')
        for i in range(clippings):
            Clipping.objects.create(user=user, book=book, content=f'Passage {i}.')
        return EmailDelivery.objects.create(user=user, **kwargs)

    def test_highlights_are_not_repeated(self):
        delivery = self.create_delivery('reader', clippings=2, number_of_highlights=500)

        self.assertTrue(delivery.send_random_highlights_per_mail())

        body = html_body(mail.outbox[0])
        self.assertEqual(body.count('class="clipping-content"'), 2)
        self.assertIn('Passage 0.', body)
        self.assertIn('Passage 1.', body)

    def test_highlights_per_mail_are_capped(self):
        delivery = self.create_delivery('reader', clippings=MAX_HIGHLIGHTS_PER_MAIL + 5, number_of_highlights=10000)

        self.assertTrue(delivery.send_random_highlights_per_mail())

        self.assertEqual(html_body(mail.outbox[0]).count('class="clipping-content"'), MAX_HIGHLIGHTS_PER_MAIL)

    def test_no_mail_without_clippings(self):
        delivery = self.create_delivery('reader', clippings=0)

        self.assertFalse(delivery.send_random_highlights_per_mail())
        self.assertEqual(mail.outbox, [])

    def run_with_one_refused_mail(self, run):
        for name in ('first', 'refused', 'last'):
            self.create_delivery(name)
        send_messages = EmailBackend.send_messages

        def refuse_one(backend, messages):
            if messages[0].to == ['refused@example.com']:
                raise SMTPSenderRefused(552, b'Message size exceeds fixed limit', 'sender@example.com')
            return send_messages(backend, messages)

        with patch.object(EmailBackend, 'send_messages', refuse_one), \
                patch.object(EmailBackend, 'close') as close:
            run()

        self.assertCountEqual(
            [message.to for message in mail.outbox], [['first@example.com'], ['last@example.com']],
        )
        self.assertIsNone(EmailDelivery.objects.get(user__username='refused').last_delivery)
        # After the refused mail, and at the end
        self.assertEqual(close.call_count, 2)

    def test_command_continues_after_a_refused_mail(self):
        self.run_with_one_refused_mail(lambda: call_command('daily_email_deliveries', stdout=StringIO()))

    def test_view_continues_after_a_refused_mail(self):
        self.run_with_one_refused_mail(
            lambda: DailyEmailDeliveryView.as_view()(RequestFactory().post('/cron/daily/')),
        )


class ActiveUsersTests(TestCase):

    def create_user(self, name):
        user = get_user_model().objects.create_user(username=name, email=f'{name}@example.com')
        book = Book.objects.create(user=user, title='Example Book')
        return [Clipping.objects.create(user=user, book=book, content=f'Passage {i}.') for i in range(2)]

    def test_counts_users_with_uploads_in_the_last_twelve_months(self):
        get_user_model().objects.create_user(username='empty', email='empty@example.com')
        recent = [clipping.id for clipping in self.create_user('recent')]
        Clipping.objects.filter(id__in=recent).update(created_at=timezone.now() - timedelta(days=360))
        for clipping in self.create_user('deleted'):
            clipping.soft_delete()  # Still uploaded something
        for name, created_at in (('old', timezone.now() - timedelta(days=370)), ('unknown', None)):
            ids = [clipping.id for clipping in self.create_user(name)]
            Clipping.objects.filter(id__in=ids).update(created_at=created_at)

        self.assertEqual(AdminStatisticsView().get_context_data()['active_user_count'], 2)

    def test_estimates_dates_of_existing_clippings(self):
        migration = import_module('clipping_manager.migrations.0018_clipping_created_at')
        now = timezone.now()
        joined = {'first': now - timedelta(days=900), 'second': now - timedelta(days=100)}
        clippings = {name: self.create_user(name) for name in joined}
        late = Clipping.objects.create(user=clippings['first'][0].user, content='Uploaded later.')
        for name, date in joined.items():
            get_user_model().objects.filter(username=name).update(date_joined=date)
        Clipping.objects.update(created_at=None)

        with connection.cursor() as cursor:
            cursor.execute(migration.ESTIMATE_RECENT_DATES)

        dates = dict(Clipping.objects.values_list('id', 'created_at'))
        self.assertEqual([dates[clipping.id] for clipping in clippings['first']], [None, None])
        self.assertEqual(dates[clippings['second'][0].id], joined['second'])
        self.assertEqual(dates[late.id], joined['second'])


class UnsubscribeTests(TestCase):

    def setUp(self):
        user = get_user_model().objects.create_user(username='reader', email='reader@example.com')
        book = Book.objects.create(user=user, title='Q&A')
        Clipping.objects.create(user=user, book=book, content='"Quoted" & <b>.')
        self.delivery = EmailDelivery.objects.create(user=user)
        self.assertTrue(self.delivery.send_random_highlights_per_mail())
        self.message = mail.outbox[0]
        self.path = self.delivery.unsubscribe_url.replace('https://reading-notes.com', '')

    def is_active(self):
        self.delivery.refresh_from_db()
        return self.delivery.active

    def test_mail_has_text_version_and_unsubscribe_links(self):
        url = self.delivery.unsubscribe_url
        raw = self.message.message()

        self.assertEqual(raw['List-Unsubscribe'], f'<{url}>')
        self.assertEqual(raw['List-Unsubscribe-Post'], 'List-Unsubscribe=One-Click')
        self.assertTrue(raw['Message-ID'].endswith('@maxi-muth.de>'))
        self.assertEqual([part.get_content_type() for part in raw.get_payload()], ['text/plain', 'text/html'])
        self.assertIn('"Quoted" & <b>.\n— Q&A\n', self.message.body)
        self.assertIn(url, self.message.body)
        self.assertIn(f'href="{url}"', html_body(self.message))
        self.assertTrue(html_body(self.message).startswith('<!DOCTYPE html>'))

    def test_opening_the_link_only_asks(self):
        response = self.client.get(self.path)

        self.assertContains(response, 'Do you want to stop')
        self.assertTrue(self.is_active())

    def test_one_click_unsubscribe(self):
        client = Client(enforce_csrf_checks=True)
        for _ in range(2):
            response = client.post(self.path, {'List-Unsubscribe': 'One-Click'})

            self.assertContains(response, 'Unsubscribed')
            self.assertFalse(self.is_active())

    def test_rejects_other_signatures(self):
        user_id, signature = self.path.strip('/').split('/')[1].split('-')
        for token in (f'{int(user_id) + 1}-{signature}', f'{user_id}-{signature[:-1]}', f'{user_id}-0'):
            with self.assertRaises(Http404):
                UnsubscribeView.as_view()(RequestFactory().post('/unsubscribe/'), token=token)
        self.assertTrue(self.is_active())

    def test_signature_is_the_same_in_the_rust_server(self):
        with self.settings(SECRET_KEY='test-secret'):
            self.assertEqual(EmailDelivery(user_id=42).unsubscribe_url, 'https://reading-notes.com/unsubscribe/42-ac567c238d2082aefeff20e4d7ecf00b94f65c97/')


class AdminStatisticsViewTests(TestCase):

    def create_delivery(self, name, clippings=2, active=True, include_in_email=True):
        user = get_user_model().objects.create_user(username=name, email=f'{name}@example.com')
        book = Book.objects.create(user=user, title='Example Book', include_in_email=include_in_email)
        EmailDelivery.objects.create(user=user, active=active)
        return [Clipping.objects.create(user=user, book=book, content=f'Passage {i}.') for i in range(clippings)]

    def test_counts_only_deliveries_with_something_to_send(self):
        self.create_delivery('counted')
        self.create_delivery('empty', clippings=0)
        self.create_delivery('inactive', active=False)
        self.create_delivery('excluded', include_in_email=False)
        for clipping in self.create_delivery('deleted'):
            clipping.soft_delete()

        self.assertEqual(AdminStatisticsView().get_context_data()['email_deliveries_count'], 1)


class DeleteAccountViewTests(TestCase):

    def test_deletes_user_and_all_related_data(self):
        user = get_user_model().objects.create_user(
            username='leaving@example.com',
            email='leaving@example.com',
            password='password',
        )
        other_user = get_user_model().objects.create_user(
            username='staying@example.com',
            email='staying@example.com',
            password='password',
        )
        book = Book.objects.create(user=user, title='Example Book')
        Clipping.objects.create(user=user, book=book, content='A highlighted passage.')
        EmailDelivery.objects.create(user=user)
        Book.objects.create(user=other_user, title='Other Book')

        request = RequestFactory().post('/delete-account/')
        request.user = user
        request.session = SessionStore()
        request._messages = FallbackStorage(request)

        response = DeleteAccountView.as_view()(request)

        self.assertEqual(response.status_code, 302)
        self.assertFalse(get_user_model().objects.filter(pk=user.pk).exists())
        self.assertFalse(Book.objects.filter(user_id=user.pk).exists())
        self.assertFalse(Clipping.objects.filter(user_id=user.pk).exists())
        self.assertFalse(EmailDelivery.objects.filter(user_id=user.pk).exists())
        self.assertTrue(Book.objects.filter(user=other_user).exists())


class DeleteClippingViewTests(TestCase):

    def setUp(self):
        self.user = get_user_model().objects.create_user(username='reader', email='reader@example.com')
        book = Book.objects.create(user=self.user, title='Example Book')
        self.clipping = Clipping.objects.create(user=self.user, book=book, content='A highlighted passage.')
        Clipping.objects.create(user=self.user, book=book, content='Another passage.')

    def delete_as(self, user):
        request = RequestFactory().post(
            '/delete-clipping/', {'clipping-id': self.clipping.id}, HTTP_REFERER='/browse/',
        )
        request.user = user
        return DeleteClipping.as_view()(request)

    def test_deletes_own_clipping(self):
        response = self.delete_as(self.user)

        self.assertEqual(response.status_code, 302)
        self.assertTrue(Clipping.with_deleted.get(pk=self.clipping.pk).deleted)

    def test_only_deletes_own_clippings(self):
        other_user = get_user_model().objects.create_user(username='other', email='other@example.com')

        with self.assertRaises(Http404):
            self.delete_as(other_user)

        self.clipping.refresh_from_db()
        self.assertFalse(self.clipping.deleted)
        self.assertEqual(self.clipping.content, 'A highlighted passage.')
