"""Scrapy spider that does the same job as the rust-scraper comparison run.

Start it with:
    scrapy runspider compare/site_spider.py -O out/scrapy.jsonl \
        -s CLOSESPIDER_PAGECOUNT=31 -s LOG_LEVEL=INFO
"""

import scrapy


class SiteSpider(scrapy.Spider):
    name = "site"
    start_urls = ["http://127.0.0.1:8099/"]

    custom_settings = {
        # Scrapy obeys robots.txt by default; keep it explicit for the report.
        "ROBOTSTXT_OBEY": True,
        "CONCURRENT_REQUESTS_PER_DOMAIN": 2,
        "DOWNLOAD_DELAY": 0.5,
        "REDIRECT_ENABLED": True,
        "USER_AGENT": "compare-bot/0.1",
        "FEED_EXPORT_ENCODING": "utf-8",
    }

    def parse(self, response):
        # The catalogue index: follow the product links only.
        for href in response.css("ul li a::attr(href)").getall():
            yield response.follow(href, callback=self.parse_page)

    def parse_page(self, response):
        yield {
            "page_url": response.url,
            "title": response.css("h1::text").get(),
            "price": response.css("span.price::text").get(),
        }
        # Follow the remaining links (this reaches /blocked/, which robots.txt denies).
        for href in response.css("a::attr(href)").getall():
            if "index.html" not in href:
                yield response.follow(href, callback=self.parse_page)
