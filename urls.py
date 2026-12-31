# -*- coding: utf-8 -*-
from django.conf.urls import url, include
from aldryn_django.utils import i18n_patterns
import aldryn_addons.urls

from clipping_manager.views import UnsubscribeView

urlpatterns = [
    url(r'^accounts/', include('allauth.urls')),
    url(r'^unsubscribe/(?P<token>[0-9]+-[0-9a-f]+)/$', UnsubscribeView.as_view(), name='unsubscribe'),
] + aldryn_addons.urls.patterns() + i18n_patterns(
    *aldryn_addons.urls.i18n_patterns()  # MUST be the last entry!
)
