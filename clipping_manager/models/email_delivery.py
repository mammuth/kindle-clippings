import logging
from email.utils import make_msgid

from django.conf import settings
from django.contrib.auth import get_user_model
from django.core.mail import EmailMultiAlternatives
from django.db import models
from django.template.loader import render_to_string
from django.utils import timezone
from django.utils.crypto import constant_time_compare, salted_hmac
from django.utils.translation import ugettext_lazy as _

from clipping_manager.models.clipping import Clipping
from clipping_manager.models.donation_config import DonationConfig

logger = logging.getLogger(__name__)

MAX_HIGHLIGHTS_PER_MAIL = 50


def close_mail_connection(connection):
    try:
        connection.close()
    except Exception as e:
        logger.warning(f'Error closing the mail connection: {repr(e)}')


class EmailDelivery(models.Model):
    user = models.OneToOneField(
        get_user_model(),
        verbose_name=_('User'),
        blank=False,
        null=False,
    )

    active = models.BooleanField(
        verbose_name=_('Active'),
        blank=False,
        default=True,
    )

    INTERVAL_DAILY = 1
    INTERVAL_BIWEEKLY = 2
    INTERVAL_WEEKLY = 3

    INTERVAL_CHOICES = (
        (INTERVAL_DAILY, _('Daily')),
        (INTERVAL_BIWEEKLY, _('Bi-weekly')),
        (INTERVAL_WEEKLY, _('Weekly')),
    )

    interval = models.PositiveSmallIntegerField(
        verbose_name=_('Interval'),
        choices=INTERVAL_CHOICES,
        blank=False,
        default=INTERVAL_DAILY,
    )

    number_of_highlights = models.PositiveSmallIntegerField(
        verbose_name=_('Number of highlights to be sent per mail'),
        blank=False,
        null=False,
        default=1,
    )

    last_delivery = models.DateTimeField(
        verbose_name=_('Last successful delivery'),
        blank=True,
        null=True,
    )

    donation_request_last_sent_at = models.DateTimeField(
        verbose_name=_('Donation request last sent at'),
        blank=True,
        null=True,
    )


    class Meta:
        verbose_name = 'Email delivery'
        verbose_name_plural = 'Email deliveries'

    def __str__(self):
        return f'E-Mail Delivery for {self.user.email} {self.get_interval_display()}'

    @staticmethod
    def _unsubscribe_signature(user_id):
        # The Rust server creates the same signatures, so links in old mails keep working there
        return salted_hmac('clipping_manager.unsubscribe', str(user_id)).hexdigest()

    @property
    def unsubscribe_url(self):
        return f'https://reading-notes.com/unsubscribe/{self.user_id}-{self._unsubscribe_signature(self.user_id)}/'

    @classmethod
    def for_unsubscribe_token(cls, token):
        """The delivery an unsubscribe link belongs to, or None if the link is invalid"""
        user_id, _, signature = token.partition('-')
        if not constant_time_compare(signature, cls._unsubscribe_signature(user_id)):
            return None
        return cls.objects.filter(user_id=user_id).first()

    def send_random_highlights_per_mail(self, connection=None):
        """Pass a mail connection to reuse it for several deliveries. The caller has to close it."""
        # ToDo: Use external service?
        if self.user.email:
            try:
                random_clipping = Clipping.objects.for_user(self.user).for_email_delivery().select_related('book').random(
                    limit=min(self.number_of_highlights, MAX_HIGHLIGHTS_PER_MAIL),
                )

                if not random_clipping:
                    return False

                donation_config = DonationConfig.current()
                show_donation_request = (
                    donation_config.should_show_request(self.donation_request_last_sent_at)
                    if donation_config else False
                )

                context = {
                    'clippings': random_clipping,
                    'donation_email_content': donation_config.email_content if donation_config else '',
                    'show_donation_request': show_donation_request,
                    'show_donation_above': show_donation_request and donation_config.should_show_above(),
                    'donation_goal_amount': donation_config.goal_amount if donation_config else '',
                    'donation_progress_percentage': donation_config.progress_percentage if donation_config else 0,
                    'unsubscribe_url': self.unsubscribe_url,
                }
                msg = EmailMultiAlternatives(
                    _('Your Daily Kindle Highlights'),
                    render_to_string('clipping_manager/email/random_clipping_mail.txt', context),
                    settings.DEFAULT_FROM_EMAIL,
                    [self.user.email],
                    connection=connection,
                    headers={
                        # The default domain is the container's host name
                        'Message-ID': make_msgid(domain=settings.DEFAULT_FROM_EMAIL.split('@')[-1]),
                        'List-Unsubscribe': f'<{self.unsubscribe_url}>',
                        'List-Unsubscribe-Post': 'List-Unsubscribe=One-Click',
                    },
                )
                msg.attach_alternative(
                    render_to_string('clipping_manager/email/random_clipping_mail.html', context), 'text/html',
                )
                if connection:
                    connection.open()  # does nothing if it's already open
                msg.send()
            except Exception as e:
                logger.error(f'Error sending highlights per mail. Exception:\n{repr(e)}')
                if connection:
                    # It may be unusable now. The next delivery opens a new one.
                    close_mail_connection(connection)
                return False
            else:
                # Update last_delivery flag on model instance
                self.last_delivery = timezone.now()
                if show_donation_request:
                    self.donation_request_last_sent_at = self.last_delivery
                self.save()
                return True
        return False
