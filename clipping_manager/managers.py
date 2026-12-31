from random import randint

from django.db import models
from django.db.models import Count


class ClippingQuerySet(models.QuerySet):

    def for_user(self, user):
        return self.filter(user=user)

    def random(self, limit=None):
        """A single random clipping, or a list of up to `limit` different ones"""
        if limit is not None:
            return list(self.order_by('?')[:limit or 1])

        count = self.aggregate(count=Count('id'))['count']
        try:
            return self.all()[randint(0, count - 1)]
        except ValueError:
            return self.none()

    def for_email_delivery(self):
        """Filter clippings to only include books marked for email delivery"""
        return self.filter(book__include_in_email=True)


class ExistingClippingsManager(models.Manager):
    
    def get_queryset(self):
        return ClippingQuerySet(self.model, using=self._db).exclude(deleted=True)
    
    def for_user(self, user):
        return self.get_queryset().for_user(user)

    def random(self, limit=None):
        return self.get_queryset().random(limit)


class AllClippingsManager(ExistingClippingsManager):

    def get_queryset(self):
        return ClippingQuerySet(self.model, using=self._db)


class BookQuerySetManager(models.QuerySet):

    def for_user(self, user):
        return self.filter(user=user)

    def not_empty(self):
        book_count = self.annotate(clippings_count = Count('clippings'))
        return book_count.filter(clippings_count__gt=0)


class MyClippingsFileManager(models.Manager):
    def create_file(self, content, language_header):
        # Make sure file creation proceeds
        # even if language_header > field's max_length
        if language_header:
            language_header = language_header if len(language_header) <= 255 else language_header[:255]

        my_clippings_file = self.create(content=content, language_header=language_header)

        return my_clippings_file
