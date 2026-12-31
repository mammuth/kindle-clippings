from django.db import migrations, models

# Nothing recorded when clippings were uploaded. New users mostly upload right after signing up, and ids are
# ascending. So a clipping is about as old as the newest account among the owners of all clippings up to it.
ESTIMATE_RECENT_DATES = """
    UPDATE clipping_manager_clipping c SET created_at = estimate.created_at
    FROM (
        SELECT c.id, max(u.date_joined) OVER (ORDER BY c.id) AS created_at
        FROM clipping_manager_clipping c JOIN auth_user u ON u.id = c.user_id
    ) estimate
    WHERE estimate.id = c.id AND estimate.created_at > now() - interval '1 year'
"""


class Migration(migrations.Migration):

    dependencies = [
        ('clipping_manager', '0017_donationconfig_show_above_percentage'),
    ]

    operations = [
        # In two steps, because adding a field with auto_now_add sets existing rows to the current time
        migrations.AddField(
            model_name='clipping',
            name='created_at',
            field=models.DateTimeField(null=True, verbose_name='Created at'),
        ),
        migrations.AlterField(
            model_name='clipping',
            name='created_at',
            field=models.DateTimeField(auto_now_add=True, null=True, verbose_name='Created at'),
        ),
        migrations.RunSQL(ESTIMATE_RECENT_DATES, migrations.RunSQL.noop),
    ]
