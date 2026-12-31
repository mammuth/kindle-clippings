from django.db import migrations, models


class Migration(migrations.Migration):

    dependencies = [
        ('clipping_manager', '0016_donation_config'),
    ]

    operations = [
        migrations.AddField(
            model_name='donationconfig',
            name='show_above_percentage',
            field=models.PositiveSmallIntegerField(default=0, help_text='How many percent of the donation requests are shown above the highlights instead of below', verbose_name='Show above percentage'),
        ),
    ]
