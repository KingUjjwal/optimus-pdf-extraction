import os
from reportlab.lib.pagesizes import letter
from reportlab.pdfgen import canvas
from reportlab.lib.units import inch


def create_invoice(path):
    c = canvas.Canvas(path, pagesize=letter)
    c.setFont("Helvetica-Bold", 24)
    c.drawString(50, 750, "INVOICE")

    c.setFont("Helvetica-Bold", 12)
    c.drawString(50, 700, "Invoice Number:")
    c.setFont("Helvetica", 12)
    c.drawString(180, 700, "INV-2026-001")

    c.setFont("Helvetica-Bold", 12)
    c.drawString(50, 680, "Date:")
    c.setFont("Helvetica", 12)
    c.drawString(180, 680, "2026-05-23")

    c.setFont("Helvetica-Bold", 12)
    c.drawString(50, 630, "Bill To:")
    c.setFont("Helvetica", 12)
    c.drawString(50, 610, "Acme Corp")

    c.setFont("Helvetica-Bold", 12)
    c.drawString(50, 530, "Description")
    c.drawString(300, 530, "Quantity")
    c.drawString(400, 530, "Unit Price")
    c.drawString(500, 530, "Amount")

    c.setFont("Helvetica", 12)
    c.drawString(50, 500, "Cloud Database Hosting")
    c.drawString(300, 500, "1")
    c.drawString(400, 500, "$500.00")
    c.drawString(500, 500, "$500.00")

    c.drawString(50, 480, "Serverless Compute")
    c.drawString(300, 480, "10")
    c.drawString(400, 480, "$0.05")
    c.drawString(500, 480, "$0.50")

    c.setFont("Helvetica-Bold", 12)
    c.drawString(400, 400, "Total:")
    c.drawString(500, 400, "$500.50")

    c.save()


def create_report(path):
    c = canvas.Canvas(path, pagesize=letter)
    c.setFont("Helvetica-Bold", 24)
    c.drawString(50, 750, "Quarterly Earnings Report")

    c.setFont("Helvetica-Bold", 14)
    c.drawString(50, 700, "Summary:")
    c.setFont("Helvetica", 12)
    c.drawString(50, 680, "This quarter we saw a 20% increase in recurring revenue.")

    c.setFont("Helvetica-Bold", 14)
    c.drawString(50, 630, "Metrics:")
    c.setFont("Helvetica", 12)
    c.drawString(50, 610, "Revenue: $1M")
    c.drawString(50, 590, "EBITDA: $200k")
    c.drawString(50, 570, "CAC: $150")
    c.save()


def create_form(path):
    c = canvas.Canvas(path, pagesize=letter)
    c.setFont("Helvetica-Bold", 24)
    c.drawString(50, 750, "Employee Intake Form")

    c.setFont("Helvetica-Bold", 12)
    c.drawString(50, 700, "First Name:")
    c.setFont("Helvetica", 12)
    c.drawString(150, 700, "John")

    c.setFont("Helvetica-Bold", 12)
    c.drawString(50, 670, "Last Name:")
    c.setFont("Helvetica", 12)
    c.drawString(150, 670, "Doe")

    c.setFont("Helvetica-Bold", 12)
    c.drawString(50, 640, "Department:")
    c.setFont("Helvetica", 12)
    c.drawString(150, 640, "Engineering")

    c.setFont("Helvetica-Bold", 12)
    c.drawString(50, 610, "Signature:")
    c.save()


def create_two_page(path):
    c = canvas.Canvas(path, pagesize=letter)
    c.setFont("Helvetica-Bold", 20)
    c.drawString(50, 750, "ALPHA PAGE ONE")
    c.setFont("Helvetica", 12)
    c.drawString(50, 700, "AlphaField: A1")
    c.drawString(50, 650, "Alpha footer line")
    c.showPage()
    c.setFont("Helvetica-Bold", 20)
    c.drawString(50, 750, "BETA PAGE TWO")
    c.setFont("Helvetica", 12)
    c.drawString(50, 700, "BetaField: B2")
    c.drawString(50, 650, "Beta footer line")
    c.showPage()
    c.save()


def create_sparse_two_page(path):
    c = canvas.Canvas(path, pagesize=letter)
    c.setFont("Helvetica-Bold", 20)
    c.drawString(50, 750, "GAMMA SPARSE TOP")
    c.showPage()
    c.setFont("Helvetica-Bold", 20)
    c.drawString(50, 750, "DELTA PAGE TWO")
    c.setFont("Helvetica", 12)
    c.drawString(50, 700, "DeltaField: D4")
    c.drawString(50, 100, "DeltaBottom: D9")
    c.showPage()
    c.save()


def create_invoice_holdout(path):
    c = canvas.Canvas(path, pagesize=letter)
    c.setFont("Helvetica-Bold", 24)
    c.drawString(50, 750, "INVOICE")

    c.setFont("Helvetica-Bold", 12)
    c.drawString(50, 700, "Invoice Number:")
    c.setFont("Helvetica", 12)
    c.drawString(180, 700, "INV-2026-999")

    c.setFont("Helvetica-Bold", 12)
    c.drawString(50, 680, "Date:")
    c.setFont("Helvetica", 12)
    c.drawString(180, 680, "2026-11-15")

    c.setFont("Helvetica-Bold", 12)
    c.drawString(50, 630, "Bill To:")
    c.setFont("Helvetica", 12)
    c.drawString(50, 610, "Globex Industries")

    c.setFont("Helvetica-Bold", 12)
    c.drawString(50, 530, "Description")
    c.drawString(300, 530, "Quantity")
    c.drawString(400, 530, "Unit Price")
    c.drawString(500, 530, "Amount")

    c.setFont("Helvetica", 12)
    c.drawString(50, 500, "Managed Postgres Cluster")
    c.drawString(300, 500, "2")
    c.drawString(400, 500, "$600.00")
    c.drawString(500, 500, "$1200.00")

    c.drawString(50, 480, "Edge Bandwidth Tier")
    c.drawString(300, 480, "40")
    c.drawString(400, 480, "$1.00")
    c.drawString(500, 480, "$40.00")

    c.setFont("Helvetica-Bold", 12)
    c.drawString(400, 400, "Total:")
    c.drawString(500, 400, "$1240.00")

    c.save()


def create_statement(path, account="ACC-1001", rows_p1=None, rows_p2=None):
    if rows_p1 is None:
        rows_p1 = [
            ("01-Jan-2026", "Opening Deposit", "$1,000.00", "$1,000.00"),
            ("05-Jan-2026", "Cloud Hosting", "$250.00", "$750.00"),
        ]
    if rows_p2 is None:
        rows_p2 = [
            ("10-Feb-2026", "Client Retainer", "$500.00", "$1,250.00"),
            ("18-Feb-2026", "Domain Renewal", "$20.00", "$1,230.00"),
        ]
    c = canvas.Canvas(path, pagesize=letter)
    c.setFont("Helvetica-Bold", 18)
    c.drawString(50, 760, "ACCOUNT STATEMENT")
    c.setFont("Helvetica-Bold", 12)
    c.drawString(50, 720, "Account Number:")
    c.setFont("Helvetica", 12)
    c.drawString(180, 720, account)

    c.setFont("Helvetica-Bold", 11)
    c.drawString(50, 670, "Date")
    c.drawString(160, 670, "Description")
    c.drawString(360, 670, "Amount")
    c.drawString(460, 670, "Balance")
    c.setFont("Helvetica", 11)
    for i, (d, desc, amt, bal) in enumerate(rows_p1):
        y = 640 - i * 22
        c.drawString(50, y, d)
        c.drawString(160, y, desc)
        c.drawString(360, y, amt)
        c.drawString(460, y, bal)

    c.showPage()
    c.setFont("Helvetica-Bold", 11)
    c.drawString(50, 720, "Date")
    c.drawString(160, 720, "Description")
    c.drawString(360, 720, "Amount")
    c.drawString(460, 720, "Balance")
    c.setFont("Helvetica", 11)
    for i, (d, desc, amt, bal) in enumerate(rows_p2):
        y = 690 - i * 22
        c.drawString(50, y, d)
        c.drawString(160, y, desc)
        c.drawString(360, y, amt)
        c.drawString(460, y, bal)
    c.showPage()
    c.save()


os.makedirs("optimus-core/tests/fixtures", exist_ok=True)
create_invoice("optimus-core/tests/fixtures/invoice.pdf")
create_invoice_holdout("optimus-core/tests/fixtures/invoice_holdout.pdf")
create_report("optimus-core/tests/fixtures/report.pdf")
create_form("optimus-core/tests/fixtures/form.pdf")
create_two_page("optimus-core/tests/fixtures/two_page.pdf")
create_sparse_two_page("optimus-core/tests/fixtures/sparse_two_page.pdf")
create_statement("optimus-core/tests/fixtures/statement.pdf")
create_statement(
    "optimus-core/tests/fixtures/statement_holdout.pdf",
    account="ACC-9999",
    rows_p1=[
        ("02-Mar-2026", "Payroll Credit", "$2,000.00", "$2,000.00"),
        ("09-Mar-2026", "Office Rent", "$800.00", "$1,200.00"),
    ],
    rows_p2=[
        ("14-Apr-2026", "Hardware Upgrade", "$300.00", "$900.00"),
        ("22-Apr-2026", "Consulting Fee", "$400.00", "$1,300.00"),
    ],
)

print("Created 8 PDF fixtures.")
