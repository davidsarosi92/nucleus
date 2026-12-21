# Django's test suite on django-nucleus-db

The backend's features (`django_nucleus/features.py`) were set by
running Django's own test suite against nucleus, a database in the
process:

```sh
git clone --depth 1 --branch 6.1.4 https://github.com/django/django djsrc
python3 -m venv venv && venv/bin/pip install -e djsrc
cd djsrc/tests
NUCLEUS_EMBEDDED_LIB=…/target/release/libnucleus_embedded.dylib \
PYTHONPATH=…/drivers/python:…/drivers/django:…/drivers/django/tests \
  ../../venv/bin/python runtests.py --settings=settings_embedded --parallel=1 \
  timezones datetimes db_functions queries select_for_update basic \
  aggregation expressions lookup model_fields ordering annotations
```

`settings_embedded.py` names two databases in memory (`default`,
`other`).  Tests that need blocking row locks are skipped with their
reason (`DatabaseFeatures.django_test_skips`).
